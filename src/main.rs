use chrono::Utc;
use log::{error, info, warn, Level, LevelFilter, Metadata, Record};
use serde::{Deserialize, Serialize};
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    thread,
};
use teloxide::{
    prelude::*,
    types::{InputFile, InputMedia, InputMediaPhoto},
};
use tokio::{
    signal,
    sync::{mpsc, Mutex},
    time,
};

/// Safely truncate a string to at most `max_chars` characters,
/// never splitting a multi-byte UTF-8 character.
fn truncate_str(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

mod config {
    use super::*;

    /// Application configuration loaded from TOML
    #[derive(Deserialize, Debug, Clone)]
    pub struct AppConfig {
        pub telegram: TelegramSettings,
    }

    /// Telegram-specific settings
    #[derive(Deserialize, Debug, Clone)]
    pub struct TelegramSettings {
        pub bot_token: String,
        pub owner_chat_id: i64,
        #[serde(default)]
        pub subscriber_lists: HashMap<String, Vec<i64>>,
        #[serde(default = "default_zmq_endpoint")]
        pub zmq_endpoint: String,
        #[serde(default)]
        pub delivery_receipts_path: Option<PathBuf>,
    }

    /// Default ZMQ endpoint if none specified
    fn default_zmq_endpoint() -> String {
        "tcp://127.0.0.1:6565".to_string()
    }

    impl AppConfig {
        /// Load configuration from ~/.corky/config.toml
        pub fn load() -> Result<Self, String> {
            let home =
                dirs::home_dir().ok_or_else(|| "Unable to determine home directory".to_string())?;
            let config_path = home.join(".corky").join("config.toml");
            let contents = fs::read_to_string(&config_path)
                .map_err(|e| format!("Failed to read {}: {}", config_path.display(), e))?;
            toml::from_str(&contents).map_err(|e| {
                // TOML diagnostics can include the original token or its value.
                let at = e.span().map_or(0, |span| span.start);
                let line = contents.as_bytes()[..at.min(contents.len())]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                format!(
                    "Invalid config TOML or [telegram] settings in {} at line {line}",
                    config_path.display()
                )
            })
        }
    }
}

mod commands {
    use super::*;
    use teloxide::utils::command::BotCommands;

    /// Supported bot commands
    #[derive(BotCommands, Clone, Debug)]
    #[command(
        rename_rule = "lowercase",
        description = "These commands are supported:"
    )]
    pub enum Command {
        #[command(description = "Display this chat's ID.")]
        Id,
        #[command(description = "Show this help text.")]
        Help,
    }

    /// Handle incoming Telegram commands
    pub async fn handle(bot: Bot, msg: Message, cmd: Command) -> Result<(), SendFailure> {
        let command = match cmd {
            Command::Id => {
                let chat_id = msg.chat.id;
                send_to_chat_with_retry_result(&bot, chat_id, &chat_id.to_string()).await?;
                "id"
            }
            Command::Help => {
                send_to_chat_with_retry_result(
                    &bot,
                    msg.chat.id,
                    &Command::descriptions().to_string(),
                )
                .await?;
                "help"
            }
        };
        info!("telegram command responded command={command}");
        Ok(())
    }

}

#[derive(Deserialize, Debug)]
struct ZmqMessage {
    #[serde(default)]
    chat_id: Option<i64>,
    #[serde(default)]
    subscriber_list: Option<String>,
    text: String,
    #[serde(default)]
    image_path: Option<String>,
    /// Stable identity for acknowledged P8 operations delivery. Existing
    /// senders omit this field and retain the fire-and-forget behavior.
    #[serde(default)]
    delivery_id: Option<String>,
    /// Telegram album fields (Option B). When all three are present and
    /// media_group_size is in 2..=10, this message is batched with siblings
    /// sharing the same media_group_id into a single sendMediaGroup call.
    /// Missing or out-of-range values fall back to single-photo delivery.
    #[serde(default)]
    media_group_id: Option<String>,
    #[serde(default)]
    media_group_size: Option<u32>,
    #[serde(default)]
    media_group_index: Option<u32>,
}

mod transport;

#[derive(Clone, Debug)]
struct OutboundReply {
    target: Vec<u8>,
    payload: Vec<u8>,
}

mod receipts;
use receipts::{DeliveryReceipt, DeliveryReceiptStore};

type ReceiptState = Arc<Mutex<DeliveryReceiptStore>>;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum DeliveryAckStatus {
    Delivered,
    RetryableFailure,
    PermanentFailure,
}

#[derive(Debug, Serialize)]
struct DeliveryAck {
    delivery_id: String,
    status: DeliveryAckStatus,
    detail: Option<String>,
}

impl DeliveryAck {
    fn outcome(&self) -> &'static str {
        match (&self.status, self.detail.as_deref()) {
            (DeliveryAckStatus::Delivered, Some("already delivered")) => "existing_receipt",
            (DeliveryAckStatus::Delivered, _) => "delivered",
            (_, Some("delivery_id reused with different content")) => "identity_conflict",
            (_, Some("photo unavailable")) => "photo_unavailable",
            (_, Some(reason)) if reason.starts_with("receipt lookup failed:") => {
                "receipt_lookup_failed"
            }
            (_, Some(reason))
                if reason
                    .starts_with("Telegram accepted message but receipt persistence failed;") =>
            {
                "receipt_write_uncertain"
            }
            (DeliveryAckStatus::RetryableFailure, _) => "retryable_failure",
            (DeliveryAckStatus::PermanentFailure, _) => "permanent_failure",
        }
    }
    fn log_identity(&self) -> String {
        // Chart delivery IDs also contain the private destination. The triggering alert ID
        // already joins the gateway, renderer, evaluator and bridge journals.
        if let Some((alert, recipient)) = self.delivery_id.rsplit_once(":chart:") {
            if recipient.parse::<i64>().is_ok() {
                return format!("alert_id={:?}", truncate_str(alert, 160));
            }
        }
        format!("delivery_id={:?}", truncate_str(&self.delivery_id, 160))
    }

    fn log_summary(&self, photo: bool, elapsed: Duration) -> String {
        let kind = if photo { "photo" } else { "text" };
        format!(
            "telegram delivery {} outcome={} kind={kind} elapsed_ms={}",
            self.log_identity(),
            self.outcome(),
            elapsed.as_millis()
        )
    }
}

fn delivery_receipts_path(settings: &config::TelegramSettings) -> Result<PathBuf, String> {
    if let Some(path) = &settings.delivery_receipts_path {
        return Ok(path.clone());
    }
    let home = dirs::home_dir()
        .ok_or_else(|| "Unable to determine home directory for delivery receipts".to_string())?;
    Ok(home.join(".corky").join("telegram-delivery-receipts.jsonl"))
}

fn current_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or_default()
}

fn delivery_ack_payload(ack: &DeliveryAck) -> Result<Vec<u8>, String> {
    serde_json::to_vec(&serde_json::json!(["ok", "delivery_ack", ack]))
        .map_err(|error| format!("serialize delivery acknowledgement: {error}"))
}

// ─── Telegram album batcher (sendMediaGroup) ────────────────────────────────
//
// When incoming ZmqMessages carry (media_group_id, media_group_size,
// media_group_index), they are batched per (group_id, chat_id) until all
// expected photos have arrived OR a deadline elapses. The complete batch
// is flushed via bot.send_media_group(...) so Telegram delivers it as a
// single album. A periodic sweeper task flushes timed-out batches; one-photo
// timeout flushes degrade to send_photo (Telegram albums require 2..=10).
//
// Telegram album constraints applied:
//   - size must be in 2..=10 to attempt media_group; otherwise legacy send_photo
//   - caption is attached ONLY to the index=0 photo; others are empty
//   - photos sorted by index before building Vec<InputMedia>
//
// Backwards-compat: messages without media_group_id take the existing
// send_to_chat_with_image_retry path unchanged.

const BATCH_DEADLINE_SECS: u64 = 5;
const BATCH_SWEEP_INTERVAL_MS: u64 = 1000;
const TELEGRAM_ALBUM_MIN: u32 = 2;
const TELEGRAM_ALBUM_MAX: u32 = 10;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BatchKey {
    group_id: String,
    chat_id: i64,
}

fn album_log_id(group: &str, chat: i64) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    // Albums live in this process. A keyed ID joins their events without exposing either input.
    static KEY: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);
    KEY.hash_one((group, chat))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PhotoEntry {
    index: u32,
    image_path: String,
    caption: String,
}

/// Pure outcome of flushing a MediaGroupBuf. Extracted from `flush_batch` so
/// the sort/branching/caption-attachment logic is unit-testable without any
/// teloxide/Telegram API dependency.
#[derive(Debug, PartialEq, Eq)]
enum FlushDecision {
    Empty,
    SinglePhoto {
        photo: PhotoEntry,
        chat_id: i64,
    },
    Album {
        items: Vec<PhotoEntry>,
        caption_index: u32,
        chat_id: i64,
    },
}

/// Resolve a buffered batch into a FlushDecision. Caption_index is always 0 —
/// callers/InputMedia builder are responsible for attaching the caption only
/// to the entry whose `index == caption_index` (or to NO entry, in the partial
/// case where index=0 never arrived).
fn plan_flush(buf: MediaGroupBuf, chat_id: i64) -> FlushDecision {
    // BTreeMap.into_values() iterates in key (index) order ascending.
    let mut items: Vec<PhotoEntry> = buf.photos.into_values().collect();
    match items.len() {
        0 => FlushDecision::Empty,
        1 => FlushDecision::SinglePhoto {
            photo: items.remove(0),
            chat_id,
        },
        _ => FlushDecision::Album {
            items,
            caption_index: 0,
            chat_id,
        },
    }
}

/// Pair each album item with an optional caption. The caption attaches ONLY to
/// the entry whose `entry.index == caption_index` (NOT positional). When the
/// idx=0 entry is missing (partial album), no item receives a caption — the
/// caption is the property of the primary chart and degrades silently when the
/// primary photo is absent.
fn build_album_input(
    items: &[PhotoEntry],
    caption_index: u32,
) -> Vec<(&PhotoEntry, Option<String>)> {
    items
        .iter()
        .map(|p| {
            let cap = if p.index == caption_index && !p.caption.is_empty() {
                Some(p.caption.clone())
            } else {
                None
            };
            (p, cap)
        })
        .collect()
}

#[derive(Debug)]
struct MediaGroupBuf {
    expected_size: u32,
    /// Keyed by media_group_index so duplicate-index re-deliveries overwrite
    /// (per Codex pre-impl finding: blind .len() on a Vec can flush early
    /// with duplicates).
    photos: BTreeMap<u32, PhotoEntry>,
    deadline: Instant,
}

type BatcherState = Arc<Mutex<HashMap<BatchKey, MediaGroupBuf>>>;

fn new_batcher() -> BatcherState {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Add a photo to the batch for (group_id, chat_id). If the batch is now
/// complete (unique indexes == expected_size), remove and return it so the
/// caller can flush. Otherwise leaves it in the map for the sweep task to
/// flush on deadline.
async fn enqueue_or_complete(
    state: &BatcherState,
    group_id: String,
    chat_id: i64,
    expected_size: u32,
    index: u32,
    image_path: String,
    caption: String,
) -> Option<MediaGroupBuf> {
    let album = album_log_id(&group_id, chat_id);
    let key = BatchKey { group_id, chat_id };
    let mut map = state.lock().await;
    let fallback = match map.get(&key) {
        Some(buf) if buf.expected_size != expected_size => Some("size_changed"),
        None if map.len() >= MAX_PENDING_ALBUMS => Some("queue_full"),
        _ => None,
    };
    if let Some(reason) = fallback {
        warn!("telegram album single_photo album={album:016x} index={index} reason={reason}");
        return Some(MediaGroupBuf {
            expected_size,
            deadline: Instant::now(),
            photos: BTreeMap::from([(
                index,
                PhotoEntry {
                    index,
                    image_path,
                    caption,
                },
            )]),
        });
    }
    let buf = map.entry(key.clone()).or_insert_with(|| MediaGroupBuf {
        expected_size,
        photos: BTreeMap::new(),
        deadline: Instant::now() + Duration::from_secs(BATCH_DEADLINE_SECS),
    });
    buf.photos.insert(
        index,
        PhotoEntry {
            index,
            image_path,
            caption,
        },
    );
    let collected = buf.photos.len() as u32;
    if collected >= buf.expected_size {
        // Complete — remove and return for immediate flush.
        info!("telegram album assembled album={album:016x} items={collected}");
        map.remove(&key)
    } else {
        None
    }
}

/// Drain expired entries from the batcher and return them for flushing.
async fn drain_expired(state: &BatcherState) -> Vec<(BatchKey, MediaGroupBuf)> {
    let now = Instant::now();
    let mut map = state.lock().await;
    let expired_keys: Vec<BatchKey> = map
        .iter()
        .filter(|(_, buf)| buf.deadline <= now)
        .map(|(k, _)| k.clone())
        .collect();
    let mut out = Vec::with_capacity(expired_keys.len());
    for k in expired_keys {
        if let Some(buf) = map.remove(&k) {
            warn!(
                "telegram album expired album={:016x} items={} expected={}",
                album_log_id(&k.group_id, k.chat_id),
                buf.photos.len(),
                buf.expected_size
            );
            out.push((k, buf));
        }
    }
    out
}

/// Flush a MediaGroupBuf: sendMediaGroup when 2..=10 unique photos, otherwise
/// degrade to single send_photo (or skip if 0 photos). Photos sorted by index
/// ascending; caption attached only to index=0.
async fn flush_batch(bot: &Bot, chat_id: i64, group: &str, buf: MediaGroupBuf) {
    let chat = ChatId(chat_id);
    let album = album_log_id(group, chat_id);

    match plan_flush(buf, chat_id) {
        FlushDecision::Empty => {
            warn!("telegram album empty album={album:016x}");
        }
        FlushDecision::SinglePhoto { photo, .. } => {
            info!(
                "telegram album submitting single photo album={album:016x} index={}",
                photo.index
            );
            send_to_chat_with_image_retry(bot, chat, &photo.caption, &photo.image_path).await;
        }
        FlushDecision::Album {
            items,
            caption_index,
            ..
        } => {
            let n = items.len() as u32;
            if n > TELEGRAM_ALBUM_MAX {
                warn!(
                    "telegram album exceeds limit album={album:016x} items={n} limit={TELEGRAM_ALBUM_MAX}"
                );
            }

            let paired = build_album_input(&items, caption_index);
            let mut media: Vec<InputMedia> =
                Vec::with_capacity(paired.len().min(TELEGRAM_ALBUM_MAX as usize));
            for (i, (entry, caption_opt)) in paired.iter().enumerate() {
                if i >= TELEGRAM_ALBUM_MAX as usize {
                    break;
                }
                let p = PathBuf::from(&entry.image_path);
                if !p.exists() {
                    error!(
                        "telegram album missing image album={album:016x} index={}",
                        entry.index
                    );
                    continue;
                }
                let input_file = InputFile::file(p);
                let mut photo = InputMediaPhoto::new(input_file);
                if let Some(cap) = caption_opt {
                    photo = photo.caption(cap.clone());
                }
                media.push(InputMedia::Photo(photo));
            }

            if media.len() < TELEGRAM_ALBUM_MIN as usize {
                if media.len() == 1 {
                    if let Some(entry) =
                        items.iter().find(|e| PathBuf::from(&e.image_path).exists())
                    {
                        send_to_chat_with_image_retry(bot, chat, &entry.caption, &entry.image_path)
                            .await;
                    }
                } else {
                    error!("telegram album has no available images album={album:016x}");
                }
                return;
            }

            send_media_group_with_retry(bot, chat, album, media).await;
        }
    }
}

/// Send an album with the same 3-retry exponential backoff as send_photo.
async fn send_media_group_with_retry(bot: &Bot, chat: ChatId, album: u64, media: Vec<InputMedia>) {
    if let Ok(messages) = send_with_retry("album", Duration::from_secs(60), || {
        bot.send_media_group(chat, media.clone())
    })
    .await
    {
        info!(
            "telegram album accepted album={album:016x} submitted={} returned={}",
            media.len(),
            messages.len()
        );
    }
}

#[derive(Clone)]
struct Bridge {
    bot: Bot,
    settings: Arc<config::TelegramSettings>,
    batcher: BatcherState,
    receipts: ReceiptState,
    replies: mpsc::Sender<OutboundReply>,
}

impl Bridge {
    async fn handle(&self, frames: transport::Frames) {
        let [sender, payload, ..] = &frames[..] else {
            warn!("ZMQ: missing sender or payload");
            return;
        };
        let cmd = match parse_command(payload) {
            Ok(cmd) => cmd,
            Err(error) => {
                warn!("ZMQ: {error}");
                return;
            }
        };
        if cmd.delivery_id.is_none() {
            process_zmq_message(&self.bot, &self.settings, &self.batcher, cmd).await;
            return;
        }
        let started = Instant::now();
        let ack =
            process_acknowledged_message(&self.bot, &self.settings, &self.receipts, &cmd).await;
        let summary = ack.log_summary(cmd.image_path.is_some(), started.elapsed());
        match ack.status {
            DeliveryAckStatus::Delivered => info!("{summary}"),
            DeliveryAckStatus::RetryableFailure | DeliveryAckStatus::PermanentFailure => {
                warn!("{summary}")
            }
        }
        match delivery_ack_payload(&ack) {
            Ok(payload) => {
                if self
                    .replies
                    .send(OutboundReply {
                        target: sender.clone(),
                        payload,
                    })
                    .await
                    .is_err()
                {
                    warn!(
                        "delivery acknowledgement reply channel closed {}",
                        ack.log_identity()
                    );
                }
            }
            Err(error) => error!(
                "delivery acknowledgement encoding failed {} error={error}",
                ack.log_identity()
            ),
        }
    }
}

fn parse_command(payload: &[u8]) -> Result<ZmqMessage, String> {
    let mut parts: Vec<serde_json::Value> = serde_json::from_slice(payload).map_err(|e| {
        format!(
            "invalid command envelope bytes={} line={} column={} category={:?}",
            payload.len(),
            e.line(),
            e.column(),
            e.classify()
        )
    })?;
    if parts.len() < 3 || parts[1].as_str() != Some("send_message") {
        return Err("expected a send_message envelope".into());
    }
    serde_json::from_value(parts[2].take()).map_err(|e| {
        format!(
            "invalid send_message payload bytes={} category={:?}",
            payload.len(),
            e.classify()
        )
    })
}

async fn process_acknowledged_message(
    bot: &Bot,
    settings: &config::TelegramSettings,
    receipts: &ReceiptState,
    cmd: &ZmqMessage,
) -> DeliveryAck {
    let delivery_id = cmd.delivery_id.clone().unwrap_or_default();
    if delivery_id.is_empty() {
        return DeliveryAck {
            delivery_id,
            status: DeliveryAckStatus::PermanentFailure,
            detail: Some("delivery_id must not be empty".to_string()),
        };
    }
    if cmd.subscriber_list.is_some()
        || cmd.media_group_id.is_some()
        || cmd.media_group_size.is_some()
        || cmd.media_group_index.is_some()
        || (cmd.image_path.is_some() && cmd.chat_id.is_none())
    {
        return DeliveryAck {
            delivery_id,
            status: DeliveryAckStatus::PermanentFailure,
            detail: Some(
                "acknowledged delivery requires one recipient for a single text or captioned photo"
                    .to_string(),
            ),
        };
    }
    let chat_id = cmd.chat_id.unwrap_or(settings.owner_chat_id);
    let image_filename = cmd
        .image_path
        .as_deref()
        .and_then(|path| Path::new(path).file_name()?.to_str());
    if cmd.image_path.is_some() && image_filename.is_none() {
        return DeliveryAck {
            delivery_id,
            status: DeliveryAckStatus::PermanentFailure,
            detail: Some("invalid photo filename".into()),
        };
    }
    // Serialize each acknowledged identity through the receipt store. This
    // prevents two concurrent redeliveries from both reaching Telegram.
    let mut store = receipts.lock().await;
    match tokio::task::block_in_place(|| {
        store.matching(&delivery_id, chat_id, &cmd.text, image_filename)
    }) {
        Err(error) => {
            return DeliveryAck {
                delivery_id,
                status: DeliveryAckStatus::RetryableFailure,
                detail: Some(format!("receipt lookup failed: {error}")),
            };
        }
        Ok(Some(true)) => {
            return DeliveryAck {
                delivery_id,
                status: DeliveryAckStatus::Delivered,
                detail: Some("already delivered".to_string()),
            };
        }
        Ok(Some(false)) => {
            return DeliveryAck {
                delivery_id,
                status: DeliveryAckStatus::PermanentFailure,
                detail: Some("delivery_id reused with different content".to_string()),
            };
        }
        Ok(None) => {}
    }
    let chat = ChatId(chat_id);
    let result = if let Some(path) = &cmd.image_path {
        if !Path::new(path).is_file() {
            return DeliveryAck {
                delivery_id,
                status: DeliveryAckStatus::RetryableFailure,
                detail: Some("photo unavailable".into()),
            };
        }
        send_with_retry("photo", Duration::from_secs(60), || {
            bot.send_photo(chat, InputFile::file(path))
                .caption(&cmd.text)
        })
        .await
    } else {
        send_with_retry("message", Duration::from_secs(30), || {
            bot.send_message(chat, &cmd.text)
        })
        .await
    };
    let message = match result {
        Ok(message) => message,
        Err(error) => {
            return DeliveryAck {
                delivery_id,
                status: error.status(),
                detail: Some(error.detail()),
            }
        }
    };
    let receipt = DeliveryReceipt {
        delivery_id: delivery_id.clone(),
        chat_id,
        text: cmd.text.clone(),
        image_filename: image_filename.map(str::to_owned),
        telegram_message_id: Some(message.id.0),
        delivered_at_ms: current_epoch_ms(),
    };
    match tokio::task::block_in_place(|| store.record(receipt)) {
        Ok(()) => DeliveryAck {
            delivery_id,
            status: DeliveryAckStatus::Delivered,
            detail: None,
        },
        Err(error) => {
            let detail = format!("Telegram accepted message but receipt persistence failed; outcome uncertain: {error}");
            DeliveryAck {
                delivery_id,
                status: DeliveryAckStatus::RetryableFailure,
                detail: Some(detail),
            }
        }
    }
}

/// Dispatch ZMQ command to appropriate chats
async fn process_zmq_message(
    bot: &Bot,
    settings: &config::TelegramSettings,
    batcher: &BatcherState,
    cmd: ZmqMessage,
) {
    let targets: &[i64] = if let Some(id) = &cmd.chat_id {
        std::slice::from_ref(id)
    } else if let Some(name) = &cmd.subscriber_list {
        let Some(list) = settings.subscriber_lists.get(name) else {
            warn!("telegram subscriber list missing name_bytes={}", name.len());
            send_to_chat_with_retry(
                bot,
                ChatId(settings.owner_chat_id),
                &format!("Warning: unknown subscriber list '{name}'"),
            )
            .await;
            return;
        };
        list
    } else {
        std::slice::from_ref(&settings.owner_chat_id)
    };

    let position = cmd
        .media_group_size
        .zip(cmd.media_group_index)
        .filter(|(size, index)| {
            (TELEGRAM_ALBUM_MIN..=TELEGRAM_ALBUM_MAX).contains(size) && index < size
        });
    for &id in targets {
        match (&cmd.image_path, &cmd.media_group_id, position) {
            (Some(path), Some(group), Some((size, index))) => {
                if let Some(batch) = enqueue_or_complete(
                    batcher,
                    group.clone(),
                    id,
                    size,
                    index,
                    path.clone(),
                    cmd.text.clone(),
                )
                .await
                {
                    flush_batch(bot, id, group, batch).await;
                }
            }
            (Some(path), ..) => {
                send_to_chat_with_image_retry(bot, ChatId(id), &cmd.text, path).await
            }
            _ => send_to_chat_with_retry(bot, ChatId(id), &cmd.text).await,
        }
    }
}

#[derive(Debug)]
enum SendFailure {
    Telegram(teloxide::RequestError),
    Timeout,
}

impl SendFailure {
    fn status(&self) -> DeliveryAckStatus {
        use teloxide::{ApiError, RequestError};
        match self {
            Self::Telegram(
                RequestError::Api(
                    ApiError::BotBlocked
                    | ApiError::BotKicked
                    | ApiError::CantTalkWithBots
                    | ApiError::CantInitiateConversation
                    | ApiError::UserDeactivated
                    | ApiError::ChatNotFound
                    | ApiError::MessageTextIsEmpty
                    | ApiError::MessageIsTooLong,
                )
                | RequestError::MigrateToChatId(_),
            ) => DeliveryAckStatus::PermanentFailure,
            _ => DeliveryAckStatus::RetryableFailure,
        }
    }

    fn diagnostic(&self) -> String {
        use teloxide::{ApiError, RequestError};
        match self {
            Self::Timeout => "request_timeout".into(),
            Self::Telegram(RequestError::InvalidJson { source, .. }) => format!(
                "invalid_json line={} column={}",
                source.line(),
                source.column()
            ),
            Self::Telegram(RequestError::Network(error)) => format!(
                "network timeout={} connect={} status={:?}",
                error.is_timeout(),
                error.is_connect(),
                error.status().map(|s| s.as_u16())
            ),
            Self::Telegram(RequestError::Api(ApiError::Unknown(_))) => "unknown_api_error".into(),
            Self::Telegram(RequestError::Api(ApiError::CantParseEntities(_))) => {
                "invalid_message_entities".into()
            }
            Self::Telegram(RequestError::MigrateToChatId(_)) => "chat_migrated".into(),
            Self::Telegram(RequestError::Io(error)) => format!("io kind={:?}", error.kind()),
            Self::Telegram(RequestError::RetryAfter(delay)) => {
                format!("rate_limited retry_seconds={}", delay.duration().as_secs())
            }
            Self::Telegram(RequestError::Api(error)) => error.to_string(),
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Timeout => "Telegram request timed out".into(),
            Self::Telegram(teloxide::RequestError::InvalidJson { source, .. }) => {
                format!("Invalid response from Telegram: {source}")
            }
            Self::Telegram(error) => error.to_string(),
        }
    }
}

async fn send_with_retry<T, R>(
    kind: &str,
    timeout: Duration,
    request: impl Fn() -> R,
) -> Result<T, SendFailure>
where
    R: std::future::IntoFuture<Output = ResponseResult<T>>,
{
    let mut delay = Duration::from_millis(500);
    let mut attempt = 1;
    loop {
        let failure = match time::timeout(timeout, request()).await {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(error)) => SendFailure::Telegram(error),
            Err(_) => SendFailure::Timeout,
        };
        let wait = match &failure {
            SendFailure::Telegram(teloxide::RequestError::RetryAfter(seconds)) => {
                seconds.duration().max(delay)
            }
            _ => delay,
        };
        if attempt >= 3
            || matches!(failure.status(), DeliveryAckStatus::PermanentFailure)
            || wait > Duration::from_secs(60)
        {
            error!(
                "telegram request failed kind={kind} attempt={attempt} reason={}",
                failure.diagnostic()
            );
            return Err(failure);
        }
        warn!(
            "telegram request retry kind={kind} attempt={attempt} delay_ms={} reason={}",
            wait.as_millis(),
            failure.diagnostic()
        );
        time::sleep(wait).await;
        delay *= 2;
        attempt += 1;
    }
}

async fn send_to_chat_with_retry_result(
    bot: &Bot,
    chat: ChatId,
    text: &str,
) -> Result<(), SendFailure> {
    let message = send_with_retry("message", Duration::from_secs(30), || {
        bot.send_message(chat, text)
    })
    .await?;
    info!(
        "telegram text accepted message_id={} text_bytes={}",
        message.id.0,
        text.len()
    );
    Ok(())
}

async fn send_to_chat_with_retry(bot: &Bot, chat: ChatId, text: &str) {
    let _ = send_to_chat_with_retry_result(bot, chat, text).await;
}

async fn send_to_chat_with_image_retry(bot: &Bot, chat: ChatId, text: &str, image_path: &str) {
    if !Path::new(image_path).is_file() {
        warn!("telegram photo unavailable fallback=text");
        send_to_chat_with_retry(bot, chat, text).await;
        return;
    }
    match send_with_retry("photo", Duration::from_secs(60), || {
        bot.send_photo(chat, InputFile::file(image_path))
            .caption(text)
    })
    .await
    {
        Ok(message) => info!(
            "telegram photo accepted message_id={} caption_bytes={}",
            message.id.0,
            text.len()
        ),
        Err(SendFailure::Telegram(teloxide::RequestError::RetryAfter(_))) => {}
        Err(failure) if matches!(failure.status(), DeliveryAckStatus::PermanentFailure) => {}
        Err(_) => {
            send_to_chat_with_retry(
                bot,
                chat,
                &format!("{text} (Image attachment failed: {image_path})"),
            )
            .await
        }
    }
}

fn stdout_is_journal() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Some(stream) = std::env::var_os("JOURNAL_STREAM") else {
            return false;
        };
        let Ok(fd) = std::fs::metadata("/proc/self/fd/1") else {
            return false;
        };
        stream
            .to_str()
            .is_some_and(|s| s == format!("{}:{}", fd.dev(), fd.ino()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn journal_prefix(journal: bool, level: Level) -> &'static str {
    if !journal {
        return "";
    }
    match level {
        Level::Error => "<3>",
        Level::Warn => "<4>",
        Level::Info => "<6>",
        Level::Debug | Level::Trace => "<7>",
    }
}

fn setup_logger() {
    struct CustomLogger {
        color: bool,
        journal: bool,
    }
    impl log::Log for CustomLogger {
        fn enabled(&self, metadata: &Metadata) -> bool {
            metadata.level() <= Level::Info
        }
        fn log(&self, record: &Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            // The dispatcher reports an unrecognized update with its entire raw JSON body.
            let message = if record.target() == "teloxide::dispatching::dispatcher"
                && record.level() == Level::Error
            {
                "telegram update could not be decoded".to_owned()
            } else {
                record.args().to_string()
            };
            let (color, prefix) = match record.level() {
                Level::Error => (31, "ERROR"),
                Level::Warn => (33, "WARN "),
                _ if message.starts_with("ZMQ: ") => (36, "ZMQ "),
                _ if message.contains("telegram") || message.contains("bot") => (32, "BOT "),
                _ if message.starts_with("Sent ") => (34, "MSG "),
                _ => (0, "INFO"),
            };
            let message = message.strip_prefix("ZMQ: ").unwrap_or(&message);
            let timestamp = Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
            let mut out = std::io::stdout().lock();
            if self.color {
                let _ = writeln!(out, "\x1b[{color}m{timestamp} [{prefix}] {message}\x1b[0m");
            } else {
                let _ = writeln!(
                    out,
                    "{}{timestamp} [{prefix}] {message}",
                    journal_prefix(self.journal, record.level())
                );
            }
        }
        fn flush(&self) {}
    }
    let _ = log::set_boxed_logger(Box::new(CustomLogger {
        color: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        journal: stdout_is_journal(),
    }))
    .map(|()| log::set_max_level(LevelFilter::Info));
}

const MAX_HANDLERS: usize = 16;
const MAX_PENDING_ALBUMS: usize = 256;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(20);

async fn polling_listener(bot: Bot) -> teloxide::update_listeners::Polling<Bot> {
    match bot.get_webhook_info().await {
        Ok(info) if info.url.is_some() => {
            if let Err(error) = bot.delete_webhook().await {
                warn!(
                    "telegram webhook removal failed reason={}",
                    SendFailure::Telegram(error).diagnostic()
                );
            }
        }
        Ok(_) => {}
        Err(error) => {
            warn!(
                "telegram webhook inspection failed reason={}",
                SendFailure::Telegram(error).diagnostic()
            );
        }
    }
    teloxide::update_listeners::Polling::builder(bot)
        .timeout(Duration::from_secs(10))
        .build()
}

fn start_dispatcher(
    bot: Bot,
) -> (
    teloxide::dispatching::ShutdownToken,
    tokio::task::JoinHandle<()>,
) {
    let handler = dptree::entry()
        .branch(
            Update::filter_message()
                .filter_command::<commands::Command>()
                .endpoint(commands::handle),
        )
        .branch(
            Update::filter_channel_post()
                .filter_command::<commands::Command>()
                .endpoint(commands::handle),
        );
    let cached = teloxide::adaptors::CacheMe::new(bot.clone());
    let mut dispatcher = Dispatcher::builder(cached.clone(), handler)
        .dependencies(dptree::deps![bot.clone()])
        // Only /id and /help are commands. Other posts are normal traffic.
        .default_handler(|_| async {})
        .error_handler(Arc::new(|error: SendFailure| async move {
            warn!("telegram command failed reason={}", error.diagnostic());
        }))
        // Preserve per-chat ordering while bounding the number of live workers.
        .distribution_function(|update| Some(update.chat().map_or(0, |c| c.id.0.rem_euclid(16))))
        .worker_queue_size(16)
        .build();
    let stop = dispatcher.shutdown_token();
    let task = tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        loop {
            match time::timeout(Duration::from_secs(10), cached.get_me().send()).await {
                Ok(Ok(me)) => {
                    let Some(username) = &me.user.username else {
                        error!("Telegram returned an invalid bot identity without a username");
                        return;
                    };
                    info!("Starting telegram_zmq_bot (@{username} )");
                    let listener = polling_listener(bot.clone()).await;
                    let errors = Arc::new(|error| async move {
                        warn!(
                            "telegram polling failed reason={}",
                            SendFailure::Telegram(error).diagnostic()
                        );
                    });
                    match dispatcher
                        .try_dispatch_with_listener(listener, errors)
                        .await
                    {
                        Ok(()) => return,
                        Err(error) => {
                            warn!(
                                "telegram polling startup failed delay_ms={} reason={}",
                                delay.as_millis(),
                                SendFailure::Telegram(error).diagnostic()
                            )
                        }
                    }
                }
                Ok(Err(error)) => {
                    warn!(
                        "telegram identity unavailable delay_ms={} reason={}",
                        delay.as_millis(),
                        SendFailure::Telegram(error).diagnostic()
                    )
                }
                Err(_) => warn!("Telegram identity request timed out. Retrying in {delay:?}"),
            }
            time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    });
    (stop, task)
}

async fn termination_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        Ok(())
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await
}

async fn load_inputs() -> Result<(config::TelegramSettings, DeliveryReceiptStore), String> {
    tokio::task::spawn_blocking(|| {
        let settings = config::AppConfig::load()?.telegram;
        let path = delivery_receipts_path(&settings)?;
        let store = DeliveryReceiptStore::open(path.clone()).map_err(|error| {
            format!(
                "cannot open delivery receipts at {}: {error}",
                path.display()
            )
        })?;
        Ok((settings, store))
    })
    .await
    .map_err(|error| format!("settings and receipt worker stopped: {error}"))?
}

fn spawn_message(
    workers: &mut tokio::task::JoinSet<()>,
    bridge: &Bridge,
    frames: transport::Frames,
) {
    let bridge = bridge.clone();
    workers.spawn(async move { bridge.handle(frames).await });
}

fn check_worker(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        error!("Delivery worker stopped: {error}");
    }
}

fn retry_pending_receipt(receipts: &ReceiptState) {
    if let Ok(mut store) = receipts.try_lock() {
        if let Err(error) = tokio::task::block_in_place(|| store.flush_pending()) {
            warn!("Pending delivery receipt is still unwritten: {error}");
        }
    }
}

async fn run() -> Result<(), String> {
    let quit = termination_signal();
    tokio::pin!(quit);
    let mut delay = Duration::from_secs(2);
    let (settings, store) = loop {
        tokio::select! {
            biased;
            signal = &mut quit => return signal.map_err(|e| e.to_string()),
            result = load_inputs() => match result {
                Ok(inputs) => break inputs,
                Err(error) => error!("Startup failed: {error}. Retrying in {delay:?}"),
            }
        }
        tokio::select! {
            signal = &mut quit => return signal.map_err(|e| e.to_string()),
            _ = time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(60));
    };

    let bot = Bot::new(&settings.bot_token);
    let (events, mut rx) = mpsc::channel(128);
    let (replies, reply_rx) = mpsc::channel(128);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (done, mut listener_done) = tokio::sync::oneshot::channel();
    let listener = {
        let stop = shutdown.clone();
        let endpoint = settings.zmq_endpoint.clone();
        thread::Builder::new()
            .name("zmq-listener".into())
            .spawn(move || {
                transport::listen(&endpoint, events, reply_rx, &stop);
                let _ = done.send(());
            })
            .map_err(|e| format!("cannot start ZMQ listener: {e}"))?
    };
    let (stop_dispatch, mut dispatch) = start_dispatcher(bot.clone());
    let bridge = Bridge {
        bot,
        settings: Arc::new(settings),
        receipts: Arc::new(Mutex::new(store)),
        batcher: new_batcher(),
        replies,
    };
    let mut workers = tokio::task::JoinSet::new();
    let mut albums = std::collections::VecDeque::<(BatchKey, MediaGroupBuf)>::new();
    let mut sweep = time::interval(Duration::from_millis(BATCH_SWEEP_INTERVAL_MS));
    sweep.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut receipt_retry = time::interval(Duration::from_secs(30));
    receipt_retry.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    let mut listener_finished = false;
    let result = loop {
        while workers.len() < MAX_HANDLERS {
            let Some((key, buf)) = albums.pop_front() else {
                break;
            };
            let bot = bridge.bot.clone();
            workers.spawn(async move {
                flush_batch(&bot, key.chat_id, &key.group_id, buf).await;
            });
        }
        tokio::select! {
            signal = &mut quit => break signal.map_err(|e| e.to_string()),
            exit = &mut dispatch => break Err(format!("Telegram dispatcher stopped unexpectedly: {exit:?}")),
            _ = &mut listener_done => {
                listener_finished = true;
                break Err("ZMQ listener stopped unexpectedly".into());
            }
            Some(exit) = workers.join_next() => check_worker(exit),
            _ = sweep.tick(), if albums.is_empty() => albums.extend(drain_expired(&bridge.batcher).await),
            _ = receipt_retry.tick() => retry_pending_receipt(&bridge.receipts),
            Some(frames) = rx.recv(), if workers.len() < MAX_HANDLERS => {
                spawn_message(&mut workers, &bridge, frames);
            }
        }
    };

    info!("Stopping telegram_zmq_bot and draining accepted work");
    rx.close();
    // During client initialization/backoff there is no active dispatcher to stop.
    let dispatch_stop = stop_dispatch.shutdown();
    if dispatch_stop.is_err() {
        dispatch.abort();
    }
    let finish = async {
        while let Some(frames) = rx.recv().await {
            if workers.len() >= MAX_HANDLERS {
                if let Some(exit) = workers.join_next().await {
                    check_worker(exit);
                }
            }
            spawn_message(&mut workers, &bridge, frames);
        }
        while let Some(exit) = workers.join_next().await {
            check_worker(exit);
        }
        albums.extend(bridge.batcher.lock().await.drain());
        for (key, buf) in albums {
            if workers.len() >= MAX_HANDLERS {
                if let Some(exit) = workers.join_next().await {
                    check_worker(exit);
                }
            }
            let bot = bridge.bot.clone();
            workers.spawn(async move { flush_batch(&bot, key.chat_id, &key.group_id, buf).await });
        }
        while let Some(exit) = workers.join_next().await {
            check_worker(exit);
        }
        retry_pending_receipt(&bridge.receipts);
        if let Ok(wait) = dispatch_stop {
            wait.await;
        }
    };
    if time::timeout(DRAIN_TIMEOUT, finish).await.is_err() {
        warn!("Shutdown deadline reached with unfinished work. Acknowledged publishers can replay their delivery IDs");
    }
    dispatch.abort();
    workers.shutdown().await;
    // Closing the reply channel lets the listener send final ACKs before leaving.
    drop(bridge);
    listener.thread().unpark();
    if !listener_finished {
        let _ = time::timeout(Duration::from_secs(2), listener_done).await;
    }
    shutdown.store(true, Ordering::Release);
    listener.thread().unpark();
    if listener.join().is_err() {
        return Err("ZMQ listener panicked".into());
    }
    result
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    setup_logger();
    match run().await {
        Ok(()) => {
            info!("telegram_zmq_bot stopped");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            error!("{error}. Exiting for service-manager restart");
            // Keep repeated worker failures below systemd's start-rate limit.
            time::sleep(Duration::from_secs(5)).await;
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod dispatcher_log_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn channel_commands_require_an_exact_name_and_the_addressed_bot() {
        use commands::Command;
        use teloxide::utils::command::BotCommands;

        let parse = |text| Command::parse(text, "CorkyBot");
        assert!(matches!(parse("/id"), Ok(Command::Id)));
        assert!(matches!(parse("/help@CorkyBot"), Ok(Command::Help)));
        for other in ["/identity", "/helpdesk", "/id@OtherBot"] {
            assert!(parse(other).is_err(), "unexpected command {other}");
        }
    }

    #[test]
    fn truncate_ascii() {
        assert_eq!(truncate_str("hello world", 5), "hello");
    }

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate_str("hi", 10), "hi");
    }

    #[test]
    fn truncate_empty() {
        assert_eq!(truncate_str("", 5), "");
    }

    #[test]
    fn truncate_emoji() {
        // Each emoji is one char but multiple bytes
        let s = "\u{1F600}\u{1F601}\u{1F602}\u{1F603}\u{1F604}"; // 5 emojis
        let result = truncate_str(s, 3);
        assert_eq!(result, "\u{1F600}\u{1F601}\u{1F602}");
    }

    #[test]
    fn truncate_mixed_utf8() {
        let s = "aBC\u{00E9}\u{00E8}fg"; // a B C é è f g
        let result = truncate_str(s, 4);
        assert_eq!(result, "aBC\u{00E9}");
    }

    #[test]
    fn truncate_exact_boundary() {
        assert_eq!(truncate_str("abcde", 5), "abcde");
    }

    #[test]
    fn truncate_zero() {
        assert_eq!(truncate_str("hello", 0), "");
    }

    #[test]
    fn truncate_cjk() {
        let s = "\u{4F60}\u{597D}\u{4E16}\u{754C}"; // 你好世界
        let result = truncate_str(s, 2);
        assert_eq!(result, "\u{4F60}\u{597D}");
    }

    // ── Batcher (G3b) tests ─────────────────────────────────────────────────
    use std::collections::BTreeMap;

    fn mk_photo(index: u32, caption: &str) -> PhotoEntry {
        PhotoEntry {
            index,
            image_path: format!("/tmp/img_{}.png", index),
            caption: caption.to_string(),
        }
    }

    fn mk_buf(expected: u32, deadline: Instant) -> MediaGroupBuf {
        MediaGroupBuf {
            expected_size: expected,
            photos: BTreeMap::new(),
            deadline,
        }
    }

    // 6. Completion semantics: inserting `expected_size` unique indexes via the
    //    raw API mirrors what `enqueue_or_complete` would observe right before
    //    it removes the entry.
    #[test]
    fn enqueue_triggers_completion_when_size_reached() {
        let mut buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(0, mk_photo(0, "primary"));
        buf.photos.insert(1, mk_photo(1, ""));
        assert_eq!(buf.photos.len() as u32, buf.expected_size);
    }

    // 7. BTreeMap.insert overwrites on duplicate key — preserves
    //    "duplicate-index re-deliveries replace, not append".
    #[test]
    fn duplicate_index_replaces_not_appends() {
        let mut buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(0, mk_photo(0, "first"));
        buf.photos.insert(0, mk_photo(0, "second"));
        assert_eq!(buf.photos.len(), 1);
        assert_eq!(buf.photos.get(&0).unwrap().caption, "second");
    }

    // 8. drain_expired selects only entries whose deadline <= now.
    #[tokio::test]
    async fn drain_expired_returns_only_past_deadline_keys() {
        let state: BatcherState = new_batcher();
        {
            let mut map = state.lock().await;
            map.insert(
                BatchKey {
                    group_id: "past".to_string(),
                    chat_id: 1,
                },
                mk_buf(2, Instant::now() - Duration::from_secs(1)),
            );
            map.insert(
                BatchKey {
                    group_id: "future".to_string(),
                    chat_id: 1,
                },
                mk_buf(2, Instant::now() + Duration::from_secs(30)),
            );
        }
        let drained = drain_expired(&state).await;
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.group_id, "past");
        // Map still contains the future entry.
        let map = state.lock().await;
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&BatchKey {
            group_id: "future".to_string(),
            chat_id: 1
        }));
    }

    // 9. Empty buffer → Empty decision.
    #[test]
    fn plan_flush_empty_returns_empty() {
        let buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        assert_eq!(plan_flush(buf, 42), FlushDecision::Empty);
    }

    // 10. Complete album: items in index order, caption_index=0, chat_id passthrough.
    #[test]
    fn plan_flush_complete_emits_sorted_album() {
        let mut buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        // Insert out of order to verify BTreeMap sort.
        buf.photos.insert(1, mk_photo(1, ""));
        buf.photos.insert(0, mk_photo(0, "primary"));
        match plan_flush(buf, 42) {
            FlushDecision::Album {
                items,
                caption_index,
                chat_id,
            } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].index, 0);
                assert_eq!(items[1].index, 1);
                assert_eq!(caption_index, 0);
                assert_eq!(chat_id, 42);
            }
            other => panic!("expected Album, got {:?}", other),
        }
    }

    // 11. Partial album (expected_size=3, only 2 collected) still planned as Album
    //     when len >= 2, in sorted order.
    #[test]
    fn plan_flush_partial_with_multiple_photos_emits_sorted_album() {
        let mut buf = mk_buf(3, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(2, mk_photo(2, ""));
        buf.photos.insert(0, mk_photo(0, "primary"));
        match plan_flush(buf, 7) {
            FlushDecision::Album {
                items,
                caption_index,
                chat_id,
            } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].index, 0);
                assert_eq!(items[1].index, 2);
                assert_eq!(caption_index, 0);
                assert_eq!(chat_id, 7);
            }
            other => panic!("expected Album, got {:?}", other),
        }
    }

    // 12. Single photo → SinglePhoto with chat_id passthrough.
    #[test]
    fn plan_flush_single_photo_returns_single_photo() {
        let mut buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(0, mk_photo(0, "lonely"));
        match plan_flush(buf, 99) {
            FlushDecision::SinglePhoto { photo, chat_id } => {
                assert_eq!(photo.index, 0);
                assert_eq!(photo.caption, "lonely");
                assert_eq!(chat_id, 99);
            }
            other => panic!("expected SinglePhoto, got {:?}", other),
        }
    }

    // 13. Boundary: deadline == now is considered expired (<= semantics).
    #[tokio::test]
    async fn drain_expired_boundary_exactly_now() {
        let state: BatcherState = new_batcher();
        let now = Instant::now();
        {
            let mut map = state.lock().await;
            map.insert(
                BatchKey {
                    group_id: "exactly-now".to_string(),
                    chat_id: 1,
                },
                mk_buf(2, now),
            );
        }
        // Ensure now() inside drain_expired is >= the stored deadline.
        tokio::time::sleep(Duration::from_millis(1)).await;
        let drained = drain_expired(&state).await;
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.group_id, "exactly-now");
    }

    // 14. Caption attaches ONLY to the entry whose index == caption_index.
    #[test]
    fn plan_flush_caption_only_attached_to_index_zero() {
        let items = vec![mk_photo(0, "primary"), mk_photo(1, "wide")];
        let paired = build_album_input(&items, 0);
        assert_eq!(paired.len(), 2);
        assert_eq!(paired[0].1.as_deref(), Some("primary"));
        assert_eq!(paired[1].1, None);
    }

    // 15. Duplicate index after partial completion: replacement preserves
    //     completion state (len == expected_size, second caption wins).
    #[test]
    fn duplicate_index_completion_interaction() {
        let mut buf = mk_buf(2, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(0, mk_photo(0, "first"));
        buf.photos.insert(1, mk_photo(1, ""));
        // Re-delivery of idx=0 with a different caption — must not bump len.
        buf.photos.insert(0, mk_photo(0, "redelivered"));
        assert_eq!(buf.photos.len() as u32, buf.expected_size);
        assert_eq!(buf.photos.get(&0).unwrap().caption, "redelivered");
    }

    // 16. Partial album where idx=0 is missing → caption attaches nowhere.
    #[test]
    fn plan_flush_partial_album_no_index_zero_caption_nowhere() {
        let mut buf = mk_buf(3, Instant::now() + Duration::from_secs(5));
        buf.photos.insert(1, mk_photo(1, "wide"));
        buf.photos.insert(2, mk_photo(2, "wider"));
        match plan_flush(buf, 5) {
            FlushDecision::Album {
                items,
                caption_index,
                chat_id,
            } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].index, 1);
                assert_eq!(items[1].index, 2);
                assert_eq!(caption_index, 0);
                assert_eq!(chat_id, 5);
                let paired = build_album_input(&items, caption_index);
                // No idx==0 present → every pair has None caption.
                for (_, cap) in &paired {
                    assert!(cap.is_none(), "expected no caption on partial album");
                }
            }
            other => panic!("expected Album, got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acknowledged_photo_records_identity_and_replays_without_another_request() {
        use std::{io::Read, net::TcpListener};
        let root = std::env::temp_dir().join(format!(
            "corky-photo-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        fs::create_dir_all(&root).unwrap();
        let image = root.join("sample.png");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bot = Bot::new("test").set_api_url(
            format!("http://{}", listener.local_addr().unwrap())
                .parse()
                .unwrap(),
        );
        let api = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(8)))
                .unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = socket.read(&mut chunk).unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&chunk[..n]);
                let request = String::from_utf8_lossy(&raw);
                if let Some((headers, body)) = request.split_once("\r\n\r\n") {
                    let complete = headers
                        .lines()
                        .find_map(|s| {
                            s.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|n| n.parse::<usize>().ok())
                        })
                        .is_some_and(|len| body.len() >= len);
                    if complete || raw.ends_with(b"0\r\n\r\n") {
                        break;
                    }
                }
            }
            let request = String::from_utf8_lossy(&raw);
            assert!(request
                .lines()
                .next()
                .unwrap()
                .to_lowercase()
                .contains("/sendphoto"));
            assert!(request.contains("Chart caption") && request.contains("sample.png"));
            let body = r#"{"ok":true,"result":{"message_id":783,"date":1700000000,"chat":{"id":-42,"type":"supergroup","title":"Fixture"},"photo":[{"file_id":"f","file_unique_id":"u","width":1,"height":1}],"caption":"Chart caption"}}"#;
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        });
        let path = root.join("receipts.jsonl");
        let receipts = Arc::new(Mutex::new(
            DeliveryReceiptStore::open(path.clone()).unwrap(),
        ));
        let settings: config::TelegramSettings =
            serde_json::from_value(serde_json::json!({"bot_token":"test","owner_chat_id":1}))
                .unwrap();
        let mut cmd:ZmqMessage=serde_json::from_value(serde_json::json!({"chat_id":-42,"delivery_id":"sample","text":"Chart caption","image_path":image})).unwrap();
        assert!(matches!(
            process_acknowledged_message(&bot, &settings, &receipts, &cmd)
                .await
                .status,
            DeliveryAckStatus::RetryableFailure
        ));
        fs::write(&image, b"fixture").unwrap();
        let ack = process_acknowledged_message(&bot, &settings, &receipts, &cmd).await;
        assert!(
            matches!(ack.status, DeliveryAckStatus::Delivered),
            "{:?}",
            ack.detail
        );
        api.join().unwrap();
        fs::remove_file(&image).unwrap();
        let retry = process_acknowledged_message(&bot, &settings, &receipts, &cmd).await;
        assert_eq!(retry.detail.as_deref(), Some("already delivered"));

        // Simulate a restart after the receipt data reached disk but its final newline did not.
        drop(receipts);
        let durable = fs::read(&path).unwrap();
        fs::write(&path, durable.strip_suffix(b"\n").unwrap()).unwrap();
        let receipts = Arc::new(Mutex::new(
            DeliveryReceiptStore::open(path.clone()).unwrap(),
        ));
        let after_restart = process_acknowledged_message(&bot, &settings, &receipts, &cmd).await;
        assert!(matches!(after_restart.status, DeliveryAckStatus::Delivered));
        assert_eq!(after_restart.detail.as_deref(), Some("already delivered"));
        cmd.image_path = Some(root.join("other.png").to_string_lossy().to_string());
        assert!(matches!(
            process_acknowledged_message(&bot, &settings, &receipts, &cmd)
                .await
                .status,
            DeliveryAckStatus::PermanentFailure
        ));
        let raw = fs::read_to_string(path).unwrap();
        assert_eq!(raw.lines().count(), 1);
        let receipt: DeliveryReceipt = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(receipt.telegram_message_id, Some(783));
        assert_eq!(receipt.image_filename.as_deref(), Some("sample.png"));
        drop(receipts);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delivery_receipt_replay_deduplicates_and_binds_content() {
        let root = std::env::temp_dir().join(format!(
            "corky-telegram-receipts-{}-{}",
            std::process::id(),
            current_epoch_ms()
        ));
        let path = root.join("receipts.jsonl");
        {
            let mut store = DeliveryReceiptStore::open(path.clone()).unwrap();
            store
                .record(DeliveryReceipt {
                    delivery_id: "delivery-1".to_string(),
                    chat_id: 7,
                    text: "critical page".to_string(),
                    image_filename: None,
                    telegram_message_id: None,
                    delivered_at_ms: 10,
                })
                .unwrap();
        }
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"{\"delivery_id\":\"interrupted").unwrap();
            file.sync_data().unwrap();
        }
        let mut store = DeliveryReceiptStore::open(path).unwrap();
        assert_eq!(
            store
                .matching("delivery-1", 7, "critical page", None)
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            store.matching("delivery-1", 7, "changed", None).unwrap(),
            Some(false)
        );
        assert_eq!(
            store.matching("unknown", 7, "critical page", None).unwrap(),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn send_message_envelope_requires_the_right_action_and_accepts_trailing_metadata() {
        let msg = parse_command(br#"["ok","send_message",{"text":"hello"},42]"#).unwrap();
        assert_eq!(msg.text, "hello");
        assert!(parse_command(br#"["ok","delivery_ack",{"text":"do not send"}]"#).is_err());
        assert!(parse_command(b"[42]").is_err());
    }

    #[tokio::test]
    async fn saturated_album_buffer_preserves_existing_groups_and_sends_overflow_individually() {
        let state = new_batcher();
        for i in 0..MAX_PENDING_ALBUMS {
            assert!(
                enqueue_or_complete(&state, i.to_string(), 7, 2, 0, "p".into(), "".into())
                    .await
                    .is_none()
            );
        }
        let single = enqueue_or_complete(&state, "next".into(), 7, 2, 0, "p".into(), "".into())
            .await
            .unwrap();
        assert_eq!(single.photos.len(), 1);
        assert_eq!(state.lock().await.len(), MAX_PENDING_ALBUMS);
        let complete = enqueue_or_complete(&state, "0".into(), 7, 2, 1, "q".into(), "".into())
            .await
            .unwrap();
        assert_eq!(complete.photos.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bridge_logs_the_same_alert_for_replay_and_conflict_without_contacting_telegram() {
        const ENV: &str = "CORKY_BRIDGE_LOG_TEST";
        if std::env::var_os(ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["bridge_logs_the_same_alert_for_replay_and_conflict_without_contacting_telegram", "--nocapture"])
                .env(ENV, "1").output().unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<_> = text
                .lines()
                .filter(|line| line.contains("telegram delivery "))
                .collect();
            assert_eq!(lines.len(), 2);
            assert!(
                lines[0].contains("outcome=existing_receipt")
                    && lines[1].contains("outcome=identity_conflict")
            );
            for line in lines {
                assert!(
                    line.contains("rule|BITFINEX|tBTCUSD|1h|123") && line.contains("kind=photo")
                );
                assert!(
                    !line.contains("private-fixture")
                        && !line.contains("-3987654")
                        && !line.contains('\x1b')
                );
            }
            return;
        }
        setup_logger();
        let root = std::env::temp_dir().join(format!("corky-bridge-log-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let id = "rule|BITFINEX|tBTCUSD|1h|123:chart:-3987654";
        let mut store = DeliveryReceiptStore::open(root.join("receipts.jsonl")).unwrap();
        store
            .record(DeliveryReceipt {
                delivery_id: id.into(),
                chat_id: -3987654,
                text: "private-fixture caption".into(),
                image_filename: Some("fixture.png".into()),
                telegram_message_id: Some(11),
                delivered_at_ms: 1,
            })
            .unwrap();
        let (tx, mut replies) = mpsc::channel(2);
        let settings =
            serde_json::from_value(serde_json::json!({"bot_token":"fixture","owner_chat_id":1}))
                .unwrap();
        let bridge = Bridge {
            bot: Bot::new("fixture").set_api_url("http://127.0.0.1:1".parse().unwrap()),
            settings: Arc::new(settings),
            receipts: Arc::new(Mutex::new(store)),
            batcher: new_batcher(),
            replies: tx,
        };
        for (caption, status) in [
            ("private-fixture caption", "delivered"),
            ("private-fixture changed", "permanent_failure"),
        ] {
            let payload = serde_json::json!(["ok","send_message",{"delivery_id":id, "chat_id":-3987654, "text":caption,"image_path":"fixture.png"}]);
            bridge
                .handle(vec![
                    b"sender".to_vec(),
                    serde_json::to_vec(&payload).unwrap(),
                ])
                .await;
            let reply = replies.recv().await.unwrap();
            assert_eq!(reply.target, b"sender");
            let ack: serde_json::Value = serde_json::from_slice(&reply.payload).unwrap();
            assert_eq!(ack[2]["delivery_id"], id);
            assert_eq!(ack[2]["status"], status);
        }
        drop(bridge);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn correlation_logs_distinguish_replay_from_an_uncertain_receipt_and_hide_message_contents() {
        for (status, detail, expected) in [
            (DeliveryAckStatus::Delivered, None, "delivered"),
            (
                DeliveryAckStatus::Delivered,
                Some("already delivered"),
                "existing_receipt",
            ),
            (
                DeliveryAckStatus::PermanentFailure,
                Some("delivery_id reused with different content"),
                "identity_conflict",
            ),
            (
                DeliveryAckStatus::RetryableFailure,
                Some("Telegram accepted message but receipt persistence failed; /private-fixture"),
                "receipt_write_uncertain",
            ),
            (
                DeliveryAckStatus::RetryableFailure,
                Some("receipt lookup failed: private-fixture"),
                "receipt_lookup_failed",
            ),
            (
                DeliveryAckStatus::RetryableFailure,
                Some("private-fixture"),
                "retryable_failure",
            ),
        ] {
            let ack = DeliveryAck {
                delivery_id: "brby|ETH|1h|123\nline".into(),
                status,
                detail: detail.map(str::to_string),
            };
            let line = ack.log_summary(true, Duration::from_millis(37));
            assert!(
                line.contains(expected)
                    && line.contains("elapsed_ms=37")
                    && line.contains("kind=photo")
            );
            assert!(
                line.contains("brby|ETH|1h|123")
                    && !line.contains("private-fixture")
                    && !line.contains('\n')
            );
        }
        let chart = DeliveryAck {
            delivery_id: "rule|BITFINEX|tBTCUSD|1h|123:chart:-3987654".into(),
            status: DeliveryAckStatus::Delivered,
            detail: None,
        };
        assert_eq!(
            chart.log_identity(),
            "alert_id=\"rule|BITFINEX|tBTCUSD|1h|123\""
        );
        let failure = SendFailure::Telegram(teloxide::RequestError::Api(
            teloxide::ApiError::Unknown("private-fixture".into()),
        ));
        assert_eq!(failure.diagnostic(), "unknown_api_error");
        let invalid =
            br#"["ok","send_message",{"text":"secret-case","chat_id":"private-fixture"}]"#;
        let error = parse_command(invalid).unwrap_err();
        assert!(
            error.contains("send_message")
                && !error.contains("fixture")
                && !error.contains("secret-case")
        );
    }

    #[test]
    fn delivery_ack_envelope_is_additive_and_stable() {
        let payload = delivery_ack_payload(&DeliveryAck {
            delivery_id: "daily:2026-07-14:+00:00:09:00".to_string(),
            status: DeliveryAckStatus::Delivered,
            detail: Some("already delivered".to_string()),
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(value[0], "ok");
        assert_eq!(value[1], "delivery_ack");
        assert_eq!(value[2]["status"], "delivered");
        assert_eq!(value[2]["delivery_id"], "daily:2026-07-14:+00:00:09:00");
    }
}
