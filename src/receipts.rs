//! The JSONL file is the durable record. A temporary, disk-backed SQLite index
//! keeps lookup memory bounded and can be rebuilt from older versions' files.
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct DeliveryReceipt {
    pub delivery_id: String,
    pub chat_id: i64,
    pub text: String,
    pub delivered_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram_message_id: Option<i32>,
}

pub(crate) struct DeliveryReceiptStore {
    file: File,
    index: Connection,
    durable_len: u64,
    append_started: bool,
    // Telegram accepted this send. Retry the write before allowing another send.
    pending: Option<DeliveryReceipt>,
}

impl DeliveryReceiptStore {
    pub fn open(path: PathBuf) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)?;
        file.try_lock()
            .map_err(|e| format!("lock {}: {e}", path.display()))?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;

        // SQLite removes the temporary database when the connection closes.
        let mut index = Connection::open("")?;
        index.execute(
            "CREATE TABLE receipts (id TEXT PRIMARY KEY, offset INTEGER NOT NULL) WITHOUT ROWID",
            [],
        )?;
        let tx = index.transaction()?;
        let mut offset = 0;
        {
            let mut insert = tx.prepare("INSERT OR REPLACE INTO receipts VALUES (?1, ?2)")?;
            let mut reader = BufReader::new(&file);
            let mut line = Vec::new();
            loop {
                line.clear();
                let size = reader.read_until(b'\n', &mut line)?;
                if size == 0 {
                    break;
                }
                let terminated = line.ends_with(b"\n");
                if terminated && line.iter().all(u8::is_ascii_whitespace) {
                    offset += size as u64;
                    continue;
                }
                let receipt: DeliveryReceipt = match serde_json::from_slice(&line) {
                    Ok(receipt) => receipt,
                    Err(_) if !terminated => {
                        file.set_len(offset)?;
                        file.sync_data()?;
                        break;
                    }
                    Err(error) => return Err(format!("invalid receipt in {} at byte {offset}: {error}", path.display()).into()),
                };
                insert.execute(params![receipt.delivery_id, i64::try_from(offset)?])?;
                offset += size as u64;
                if !terminated {
                    // Telegram already accepted this delivery. Finish the separator before appending another receipt.
                    (&file).write_all(b"\n")?;
                    file.sync_data()?;
                    offset += 1;
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(Self {
            file,
            index,
            durable_len: offset,
            append_started: false,
            pending: None,
        })
    }

    pub fn matching(
        &mut self,
        delivery_id: &str,
        chat_id: i64,
        text: &str,
        image_filename: Option<&str>,
    ) -> Result<Option<bool>> {
        self.flush_pending()?;
        if self.file.metadata()?.len() != self.durable_len {
            return Err("receipt file changed while the bot was running".into());
        }
        let offset: Option<i64> = self
            .index
            .query_row(
                "SELECT offset FROM receipts WHERE id = ?1",
                [delivery_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(offset) = offset else {
            return Ok(None);
        };
        self.file.seek(SeekFrom::Start(offset.try_into()?))?;
        let mut line = Vec::new();
        BufReader::new(&self.file).read_until(b'\n', &mut line)?;
        let receipt: DeliveryReceipt = serde_json::from_slice(&line)?;
        if receipt.delivery_id != delivery_id {
            return Err("receipt file changed while the bot was running".into());
        }
        Ok(Some(
            receipt.chat_id == chat_id
                && receipt.text == text
                && receipt.image_filename.as_deref() == image_filename,
        ))
    }

    pub fn record(&mut self, receipt: DeliveryReceipt) -> Result<()> {
        self.flush_pending()?;
        self.pending = Some(receipt);
        self.flush_pending()
    }

    pub fn flush_pending(&mut self) -> Result<()> {
        let Some(receipt) = &self.pending else {
            return Ok(());
        };
        let mut line = serde_json::to_vec(receipt)?;
        line.push(b'\n');
        // A previous failed append or sync can have left part or all of this
        // same record at the end. Keep every previously committed byte.
        let size = self.file.metadata()?.len();
        if size != self.durable_len {
            if !self.append_started
                || size < self.durable_len
                || size - self.durable_len > line.len() as u64
            {
                return Err("receipt file changed outside the pending append".into());
            }
            self.file.set_len(self.durable_len)?;
        }
        self.append_started = true;
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.index.execute(
            "INSERT INTO receipts VALUES (?1, ?2)",
            params![receipt.delivery_id, i64::try_from(self.durable_len)?],
        )?;
        self.durable_len += line.len() as u64;
        self.append_started = false;
        self.pending = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn a_complete_photo_receipt_survives_a_crash_before_the_final_newline() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "corky-photo-receipt-{}-{nonce}",
            std::process::id()
        ));
        let photo = DeliveryReceipt {
            delivery_id: "closed-bar-photo".into(),
            chat_id: 7,
            text: "Blue → yellow o\n1h".into(),
            delivered_at_ms: 42,
            image_filename: Some("chart.png".into()),
            telegram_message_id: Some(101),
        };
        let before = serde_json::to_vec(&photo).unwrap();
        fs::write(&path, &before).unwrap();
        for _ in 0..2 {
            let mut store = DeliveryReceiptStore::open(path.clone()).unwrap();
            assert_eq!(
                store
                    .matching(&photo.delivery_id, 7, &photo.text, Some("chart.png"))
                    .unwrap(),
                Some(true)
            );
            assert_eq!(
                store
                    .matching(&photo.delivery_id, 8, &photo.text, Some("chart.png"))
                    .unwrap(),
                Some(false)
            );
        }
        assert_eq!(
            fs::read(&path).unwrap(),
            [before.as_slice(), b"\n"].concat()
        );
        {
            let mut recovered = DeliveryReceiptStore::open(path.clone()).unwrap();
            recovered.record(DeliveryReceipt {
                delivery_id: "next".into(), chat_id: 7, text: "next close".into(),
                delivered_at_ms: 43, image_filename: None, telegram_message_id: None,
            }).unwrap();
        }
        let mut reopened = DeliveryReceiptStore::open(path.clone()).unwrap();
        assert_eq!(reopened.matching("next", 7, "next close", None).unwrap(), Some(true));
        assert_eq!(reopened.matching(&photo.delivery_id, 7, &photo.text, Some("chart.png")).unwrap(), Some(true));
        drop(reopened);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn every_incomplete_photo_tail_preserves_the_earlier_receipt_and_the_next_append() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("corky-cut-receipt-{}-{nonce}", std::process::id()));
        let receipt = |id: &str| DeliveryReceipt {
            delivery_id: id.into(),
            chat_id: 42,
            text: "🔵 → 🟡\nBTC".into(),
            delivered_at_ms: 7,
            image_filename: Some("candle.png".into()),
            telegram_message_id: Some(31),
        };
        let first = receipt("before");
        let mut prefix = serde_json::to_vec(&first).unwrap();
        prefix.push(b'\n');
        let tail = serde_json::to_vec(&receipt("cut")).unwrap();
        for n in 0..tail.len() {
            let mut initial = prefix.clone();
            initial.extend_from_slice(&tail[..n]);
            fs::write(&path, initial).unwrap();
            let mut store = DeliveryReceiptStore::open(path.clone()).unwrap();
            let matches = |s: &mut DeliveryReceiptStore, id: &str| {
                s.matching(id, 42, &first.text, Some("candle.png")).unwrap()
            };
            assert_eq!(matches(&mut store, "before"), Some(true), "cut at byte {n}");
            assert_eq!(matches(&mut store, "cut"), None, "cut at byte {n}");
            store.record(receipt("after")).unwrap();
            drop(store);
            let mut restart = DeliveryReceiptStore::open(path.clone()).unwrap();
            assert_eq!(matches(&mut restart, "before"), Some(true));
            assert_eq!(matches(&mut restart, "after"), Some(true));
            assert_eq!(matches(&mut restart, "cut"), None);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_append_is_retried_before_sending_again() {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("corky-receipt-{}-{nonce}", std::process::id()));
        let mut store = DeliveryReceiptStore::open(path.clone()).unwrap();
        assert!(DeliveryReceiptStore::open(path.clone()).is_err());
        let record = |id: &str| DeliveryReceipt {
            delivery_id: id.into(),
            chat_id: 7,
            text: "page".into(),
            image_filename: None,
            telegram_message_id: None,
            delivered_at_ms: 10,
        };
        store.record(record("first")).unwrap();
        // A read-only descriptor forces a real write failure without filling the disk.
        let writable = std::mem::replace(&mut store.file, File::open(&path).unwrap());
        assert!(store.record(record("second")).is_err());
        assert!(store.matching("second", 7, "page", None).is_err());
        store.file = writable;
        store.file.write_all(b"{\"interrupted\":").unwrap();
        assert_eq!(
            store.matching("second", 7, "page", None).unwrap(),
            Some(true)
        );
        drop(store);
        let mut reopened = DeliveryReceiptStore::open(path.clone()).unwrap();
        assert_eq!(
            reopened.matching("first", 7, "page", None).unwrap(),
            Some(true)
        );
        assert_eq!(
            reopened.matching("second", 7, "page", None).unwrap(),
            Some(true)
        );
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        drop(reopened);
        fs::remove_file(&path).unwrap();
    }
}
