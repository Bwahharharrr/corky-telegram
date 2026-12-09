use super::*;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn concurrent_album_recipients_have_separate_trace_ids_without_paths_or_chat_contents() {
    const CHILD: &str = "CORKY_TEST_ALBUM_LOGS";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["concurrent_album_recipients_have_separate_trace_ids_without_paths_or_chat_contents", "--nocapture"])
            .env(CHILD, "1").output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = String::from_utf8(output.stdout).unwrap();
        assert!(!log.contains("private-fixture") && !log.contains("-398765"));
        let mut albums = BTreeMap::<String, Vec<&str>>::new();
        for line in log.lines().filter(|line| line.contains("telegram album ")) {
            let id = line
                .split_once("album=")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap();
            assert_eq!(id.len(), 16);
            assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
            albums.entry(id.to_owned()).or_default().push(line);
        }
        assert_eq!(albums.len(), 2);
        assert_eq!(log.matches("telegram album assembled").count(), 1);
        assert_eq!(log.matches("telegram album expired").count(), 1);
        for lines in albums.values() {
            assert_eq!(lines.len(), 4);
            assert!(lines[1].contains("missing image") && lines[1].contains("index=0"));
            assert!(lines[2].contains("missing image") && lines[2].contains("index=1"));
            assert!(lines[3].contains("no available images"));
        }
        return;
    }
    setup_logger();
    let bot = Bot::new("fixture").set_api_url("http://127.0.0.1:1".parse().unwrap());
    let batcher = new_batcher();
    let group = "private-fixture group\nprivate-fixture detail";
    let path = std::env::temp_dir().join(format!(
        "private-fixture-unavailable-{}",
        std::process::id()
    ));
    for (recipient, expected) in [(-3987654, 2), (-3987655, 3)] {
        for index in 0..2 {
            if let Some(batch) = enqueue_or_complete(
                &batcher,
                group.into(),
                recipient,
                expected,
                index,
                path.to_string_lossy().into_owned(),
                "private-fixture caption".into(),
            )
            .await
            {
                flush_batch(&bot, recipient, group, batch).await;
            }
        }
    }
    for batch in batcher.lock().await.values_mut() {
        batch.deadline = Instant::now();
    }
    for (key, batch) in drain_expired(&batcher).await {
        flush_batch(&bot, key.chat_id, &key.group_id, batch).await;
    }
}

// Run the real dispatcher in a child so its process-global logger is isolated from other tests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_updates_and_bad_polling_responses_never_print_the_chat() {
    const CHILD: &str = "CORKY_TEST_DISPATCHER_LOGS";
    let Ok(webhook) = std::env::var(CHILD) else {
        for mode in ["inspection_error", "existing", "none"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "ordinary_updates_and_bad_polling_responses_never_print_the_chat",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let logged = String::from_utf8(output.stdout).unwrap();
            for (fragment, expected) in [
                (
                    "telegram webhook inspection failed reason=invalid_json line=",
                    usize::from(mode == "inspection_error"),
                ),
                (
                    "telegram webhook removal failed reason=invalid_json line=",
                    usize::from(mode == "existing"),
                ),
                ("telegram polling failed reason=invalid_json line=", 1),
                ("telegram update could not be decoded", 1),
                ("telegram command failed reason=", 1),
            ] {
                assert_eq!(
                    logged.matches(fragment).count(),
                    expected,
                    "{mode}: {fragment}"
                );
            }
            for private in ["private-fixture", "-3987654", "Unhandled update", "raw:"] {
                assert!(
                    !logged.contains(private),
                    "{mode}: dispatcher printed {private}"
                );
            }
        }
        return;
    };
    setup_logger();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bot = Bot::new("fixture").set_api_url(
        format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap(),
    );
    let (progress, mut events) = mpsc::unbounded_channel();
    let api = tokio::spawn(async move {
        let mut polls = 0;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            let path = request
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_ascii_lowercase();
            let mut header = String::new();
            let mut length = 0;
            loop {
                header.clear();
                let bytes = reader.read_line(&mut header).await.unwrap();
                if bytes == 0 || header == "\r\n" {
                    break;
                }
                if let Some((key, value)) = header.split_once(':') {
                    if key.eq_ignore_ascii_case("Content-Length") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
            }
            let mut request_body = vec![0; length];
            reader.read_exact(&mut request_body).await.unwrap();
            let body = if path.ends_with("/getme") {
                json!({"ok":true,"result":{"id":42,"is_bot":true,"first_name":"Fixture","username":"FixtureBot",
                    "can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false,
                    "has_main_web_app":false}}).to_string()
            } else if path.ends_with("/getwebhookinfo") {
                match webhook.as_str() {
                    "inspection_error" => "private-fixture webhook response".into(),
                    "existing" | "none" => {
                        let url = if webhook == "existing" {
                            "https://example.invalid/private-fixture"
                        } else {
                            ""
                        };
                        json!({"ok":true,"result":{"url":url,"has_custom_certificate":false,"pending_update_count":0}}).to_string()
                    }
                    _ => panic!("unexpected fixture mode"),
                }
            } else if path.ends_with("/deletewebhook") {
                assert_eq!(webhook, "existing");
                "private-fixture removal response".into()
            } else if path.ends_with("/sendmessage") {
                progress.send("command").unwrap();
                json!({"ok":false,"error_code":400,"description":"Bad Request: chat not found"})
                    .to_string()
            } else {
                assert!(path.ends_with("/getupdates"));
                polls += 1;
                match polls {
                    1 => {
                        let chat = json!({"id":-3987654,"type":"supergroup","title":"private-fixture group"});
                        json!({"ok":true,"result":[
                            {"update_id":6,"message":{"message_id":7,"date":1700000000,"chat":chat,"text":"private-fixture ordinary post"}},
                            {"update_id":7,"future_update":{"text":"private-fixture unknown update"}},
                            {"update_id":8,"message":{"message_id":8,"date":1700000000,"chat":chat,"text":"/help"}}
                        ]}).to_string()
                    }
                    2 => "private-fixture invalid getUpdates body".into(),
                    _ => {
                        if polls == 3 {
                            progress.send("poll_recovered").unwrap();
                        }
                        time::sleep(Duration::from_millis(25)).await;
                        r#"{"ok":true,"result":[]}"#.into()
                    }
                }
            };
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = reader.get_mut().write_all(reply.as_bytes()).await;
        }
    });
    let (stop, dispatch) = start_dispatcher(bot);
    time::timeout(Duration::from_secs(12), async {
        let mut observed = vec![events.recv().await.unwrap(), events.recv().await.unwrap()];
        observed.sort_unstable();
        assert_eq!(observed, ["command", "poll_recovered"]);
        stop.shutdown().unwrap().await;
        dispatch.await.unwrap();
    })
    .await
    .expect("fixture Telegram dispatcher failed to finish");
    api.abort();
}
