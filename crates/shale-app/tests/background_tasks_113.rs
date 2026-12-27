//! End-to-end engine regression tests for issue #113:
//! ChatGPT import, conversation export, model refresh, and cost summary run as
//! tracked background tasks that deduplicate/coalesce concurrent requests and
//! cancel/drain cleanly on shutdown before SQLite WAL checkpointing.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Conversation, ConversationTree, CoreEvent, CostPeriod, ExportFormat, Message,
    MessageStatus, NotificationLevel, ProviderConfig, ProviderKind, SecretKey, SecretStore,
    TokenUsage,
};
use shale_store::secrets::checkpoint_store_wal;
use shale_store::{MAX_IMPORT_BYTES, MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 3,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

async fn recv_until<F, T>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

async fn read_http_headers(socket: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = socket.read(&mut tmp).await.expect("read http headers");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
}

fn write_chatgpt_export(dir: &std::path::Path, count: usize) -> std::path::PathBuf {
    let mut conversations = Vec::with_capacity(count);
    for i in 0..count {
        let conv_id = format!("conv-{i:04}");
        let root_id = format!("root-{i:04}");
        let user_id = format!("user-{i:04}");
        let asst_id = format!("asst-{i:04}");
        let base_ts = 1_700_000_000.0 + (i as f64) * 10.0;
        conversations.push(json!({
            "id": conv_id,
            "title": format!("Imported Conversation #{i}"),
            "create_time": base_ts,
            "update_time": base_ts + 5.0,
            "current_node": asst_id,
            "default_model_slug": "gpt-4o",
            "mapping": {
                root_id.clone(): {
                    "id": root_id,
                    "parent": null,
                    "children": [user_id],
                    "message": null
                },
                user_id.clone(): {
                    "id": user_id,
                    "parent": root_id,
                    "children": [asst_id],
                    "message": {
                        "id": user_id,
                        "author": { "role": "user" },
                        "create_time": base_ts + 1.0,
                        "content": { "content_type": "text", "parts": [format!("Question number {i}")] }
                    }
                },
                asst_id.clone(): {
                    "id": asst_id,
                    "parent": user_id,
                    "children": [],
                    "message": {
                        "id": asst_id,
                        "author": { "role": "assistant" },
                        "create_time": base_ts + 2.0,
                        "content": { "content_type": "text", "parts": [format!("Answer number {i}")] }
                    }
                }
            }
        }));
    }
    let path = dir.join("conversations.json");
    let body = serde_json::to_string(&conversations).expect("serialize chatgpt export");
    std::fs::write(&path, body).expect("write conversations.json");
    path
}

#[tokio::test]
async fn refresh_models_deduplicates_in_flight_and_cancels_on_shutdown() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock models server");
    let addr = listener.local_addr().expect("local addr");

    let hit_count = Arc::new(AtomicUsize::new(0));
    let first_hit_notify = Arc::new(Notify::new());
    let release_first = Arc::new(Notify::new());
    let second_hit_notify = Arc::new(Notify::new());

    let srv_hits = Arc::clone(&hit_count);
    let srv_first_hit = Arc::clone(&first_hit_notify);
    let srv_release = Arc::clone(&release_first);
    let srv_second_hit = Arc::clone(&second_hit_notify);

    let server_task = tokio::spawn(async move {
        // Request 1: held until released by test so duplicate RefreshModels overlaps it.
        if let Ok((mut sock, _)) = listener.accept().await {
            read_http_headers(&mut sock).await;
            srv_hits.fetch_add(1, Ordering::SeqCst);
            srv_first_hit.notify_one();
            srv_release.notified().await;
            let body = r#"{"object":"list","data":[{"id":"mock-model-1","object":"model"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }

        // Request 2: hangs open indefinitely to verify clean shutdown cancellation.
        if let Ok((mut sock, _)) = listener.accept().await {
            read_http_headers(&mut sock).await;
            srv_hits.fetch_add(1, Ordering::SeqCst);
            srv_second_hit.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.display_name = "Local Mock".into();
    cfg.base_url = format!("http://{addr}/v1");
    let provider_id = cfg.id;
    store.upsert_provider_config(&cfg).expect("upsert provider");
    secrets
        .set(&cfg.keychain_account, &SecretKey::new("test-key"))
        .expect("set api key");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Dispatch first RefreshModels and wait until it is in flight at the HTTP server.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
        })
        .expect("send refresh 1");
    tokio::time::timeout(Duration::from_secs(3), first_hit_notify.notified())
        .await
        .expect("first refresh request reached server");
    assert_eq!(handle.active_background_task_count(), 1);

    // Dispatch a duplicate RefreshModels while the first is still in flight.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
        })
        .expect("send duplicate refresh");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        hit_count.load(Ordering::SeqCst),
        1,
        "duplicate RefreshModels must be deduplicated while first is in flight"
    );

    // Release the first response and verify ModelsUpdated arrives.
    release_first.notify_one();
    let models = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(pid),
            models,
            ..
        } if pid == provider_id => Some(models),
        _ => None,
    })
    .await;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "mock-model-1");

    // Start a second RefreshModels that hangs indefinitely, then shut down the engine.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
        })
        .expect("send hanging refresh");
    tokio::time::timeout(Duration::from_secs(3), second_hit_notify.notified())
        .await
        .expect("second refresh request reached server");

    tokio::time::timeout(Duration::from_secs(2), handle.shutdown_and_wait())
        .await
        .expect("shutdown_and_wait must cancel hanging RefreshModels promptly");

    server_task.abort();
}

#[tokio::test]
async fn chatgpt_import_deduplicates_and_cancels_cleanly_on_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let export_path = write_chatgpt_export(dir.path(), 500);

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).expect("open file store"));

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Send two concurrent ImportChatGpt commands back-to-back.
    let path_str = export_path.to_string_lossy().into_owned();
    handle
        .send(AppCommand::ImportChatGpt {
            source_path: path_str.clone(),
        })
        .expect("send import 1");
    handle
        .send(AppCommand::ImportChatGpt {
            source_path: path_str,
        })
        .expect("send import 2");

    // Wait for deduplication notice and first progress report (at 25 conversations).
    let mut saw_dedup = false;
    let mut saw_progress = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(saw_dedup && saw_progress) {
            match rx.recv().await.expect("event channel closed") {
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title,
                    ..
                } if title == "ChatGPT Import In Progress" => {
                    saw_dedup = true;
                }
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title,
                    ..
                } if title == "Importing ChatGPT Export" => {
                    saw_progress = true;
                }
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    message,
                    ..
                } => panic!("unexpected import error: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("expected deduplication notice and progress notification");

    // Trigger clean shutdown mid-import; must cancel between conversations and drain cleanly.
    tokio::time::timeout(Duration::from_secs(5), handle.shutdown_and_wait())
        .await
        .expect("shutdown_and_wait must cancel and await ChatGPT import cleanly");

    // Drain any buffered notifications and verify partial-import warning was emitted
    // (or, if the host finished all 500 before cancel landed, at least verify clean drain).
    let mut saw_cancelled_notice = false;
    let mut saw_complete_notice = false;
    while let Ok(ev) = rx.try_recv() {
        if let CoreEvent::Notification {
            level,
            title,
            message,
        } = ev
        {
            if level == NotificationLevel::Warning
                && title == "ChatGPT Import Cancelled"
                && message.contains("partially imported")
            {
                saw_cancelled_notice = true;
            } else if level == NotificationLevel::Success && title == "ChatGPT Import Complete" {
                saw_complete_notice = true;
            }
        }
    }
    assert!(
        saw_cancelled_notice || saw_complete_notice,
        "expected either partial cancellation notice or completion notice"
    );

    let imported_count = store
        .list_conversations()
        .expect("list conversations")
        .len();
    assert!(
        imported_count >= 25,
        "expected at least 25 committed conversations, got {imported_count}"
    );
    if saw_cancelled_notice {
        assert!(
            imported_count < 500,
            "cancelled import should stop before importing all 500 conversations (got {imported_count})"
        );
    }

    // Wait briefly for auxiliary RSS/search tasks to drop their Arc<Store> clones.
    let mut strong_count = Arc::strong_count(&store);
    for _ in 0..50 {
        if strong_count <= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        strong_count = Arc::strong_count(&store);
    }
    assert_eq!(
        strong_count, 1,
        "all engine store references must be released after shutdown"
    );

    // WAL checkpoint must complete without busy contention.
    let wal = checkpoint_store_wal(&store).expect("checkpoint WAL");
    assert_eq!(wal.busy, 0, "WAL checkpoint must not encounter busy writer");
}

#[tokio::test]
async fn cost_summary_coalesces_requests_and_drains_cleanly() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    let conv = Conversation::new("Cost Test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = Message::user(conv_id, None, "hello");
    let u_id = tree.insert_message(user).expect("insert user");
    let mut asst = Message::assistant(
        conv_id,
        Some(u_id),
        ProviderKind::OpenAi,
        "gpt-5.4",
        "world",
        MessageStatus::Complete,
    );
    asst.usage = Some(TokenUsage {
        input_tokens: 1_000,
        output_tokens: 500,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        reasoning_tokens: 0,
        provider_cost_usd: None,
    });
    tree.insert_message(asst).expect("insert assistant");
    store.save_tree(&tree).expect("save tree");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Send rapid duplicate + period-switch cost summary requests.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last7Days,
        })
        .expect("send 7d #1");
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last7Days,
        })
        .expect("send 7d #2");
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .expect("send all-time");

    let summary = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(summary.total_requests, 1);

    tokio::time::timeout(Duration::from_secs(2), handle.shutdown_and_wait())
        .await
        .expect("shutdown_and_wait completes cleanly");
}

#[tokio::test]
async fn export_conversation_deduplicates_and_drains_on_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let export_path = dir.path().join("chat.md");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let conv = Conversation::new("Export Deduplication");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(Message::user(conv_id, None, "Export me"))
        .expect("insert user");
    store.save_tree(&tree).expect("save tree");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let dest = export_path.to_string_lossy().into_owned();
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: dest.clone(),
        })
        .expect("send export 1");
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: dest,
        })
        .expect("send export 2");

    // The second request is dropped, and the user is told.
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Export already running" => Some(()),
        CoreEvent::Notification { title, .. } => panic!("unexpected notification: {title}"),
        _ => None,
    })
    .await;
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("export failed: {message}"),
        _ => None,
    })
    .await;

    let exported = std::fs::read_to_string(&export_path).expect("read exported markdown");
    assert!(exported.contains("Export Deduplication"));

    tokio::time::timeout(Duration::from_secs(2), handle.shutdown_and_wait())
        .await
        .expect("shutdown_and_wait completes cleanly");
}

#[tokio::test]
async fn spawn_dedicated_shutdown_and_wait_does_not_panic_and_drains_tasks() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock models server");
    let addr = listener.local_addr().expect("local addr");
    let hit_notify = Arc::new(Notify::new());
    let srv_hit = Arc::clone(&hit_notify);

    let server_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            read_http_headers(&mut sock).await;
            srv_hit.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.display_name = "Dedicated Mock".into();
    cfg.base_url = format!("http://{addr}/v1");
    let provider_id = cfg.id;
    store.upsert_provider_config(&cfg).expect("upsert provider");
    secrets
        .set(&cfg.keychain_account, &SecretKey::new("test-key"))
        .expect("set api key");

    let (handle, mut rx) =
        ShaleEngine::spawn_dedicated(store.clone(), secrets, test_engine_config())
            .expect("spawn dedicated engine");
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAiCompatible,
        })
        .expect("send hanging refresh");
    tokio::time::timeout(Duration::from_secs(3), hit_notify.notified())
        .await
        .expect("refresh request reached server");
    assert_eq!(handle.active_background_task_count(), 1);

    // Calling shutdown_and_wait from within an async Tokio context must offload
    // dedicated runtime teardown instead of panicking.
    tokio::time::timeout(Duration::from_secs(5), handle.shutdown_and_wait())
        .await
        .expect("shutdown_and_wait on spawn_dedicated must complete without panicking");

    let mut strong_count = Arc::strong_count(&store);
    for _ in 0..50 {
        if strong_count <= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        strong_count = Arc::strong_count(&store);
    }
    assert_eq!(
        strong_count, 1,
        "all engine store references must be released after dedicated async shutdown"
    );

    server_task.abort();
}

#[test]
fn spawn_dedicated_sync_shutdown_drains_engine_teardown_cleanly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale-dedicated-sync.db");
    let export_path = write_chatgpt_export(dir.path(), 500);

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).expect("open file store"));

    let (handle, mut rx) =
        ShaleEngine::spawn_dedicated(store.clone(), secrets, test_engine_config())
            .expect("spawn dedicated engine");

    // Wait for bootstrap synchronously.
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    while !(got_convs && got_providers && got_cost) {
        match rx.blocking_recv().expect("channel closed during bootstrap") {
            CoreEvent::ConversationsLoaded { .. } => got_convs = true,
            CoreEvent::ProvidersUpdated { .. } => got_providers = true,
            CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
            _ => {}
        }
    }

    handle
        .send(AppCommand::ImportChatGpt {
            source_path: export_path.to_string_lossy().into_owned(),
        })
        .expect("send import");

    // Wait until the background import is actively running and has reported progress.
    loop {
        match rx
            .blocking_recv()
            .expect("channel closed while waiting for import progress")
        {
            CoreEvent::Notification {
                level: NotificationLevel::Info,
                title,
                ..
            } if title == "Importing ChatGPT Export" => break,
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                message,
                ..
            } => panic!("unexpected import error: {message}"),
            _ => {}
        }
    }

    // Synchronous shutdown must await engine_loop_handle teardown on the dedicated
    // runtime before shutting it down, so background tasks cancel and drain cleanly.
    handle.shutdown();

    let mut saw_cancelled_notice = false;
    let mut saw_complete_notice = false;
    while let Ok(ev) = rx.try_recv() {
        if let CoreEvent::Notification {
            level,
            title,
            message,
        } = ev
        {
            if level == NotificationLevel::Warning
                && title == "ChatGPT Import Cancelled"
                && message.contains("partially imported")
            {
                saw_cancelled_notice = true;
            } else if level == NotificationLevel::Success && title == "ChatGPT Import Complete" {
                saw_complete_notice = true;
            }
        }
    }
    assert!(
        saw_cancelled_notice || saw_complete_notice,
        "sync shutdown must drain import task before tearing down dedicated runtime"
    );

    assert_eq!(
        Arc::strong_count(&store),
        1,
        "all engine store references must be released after dedicated sync shutdown"
    );

    let wal = checkpoint_store_wal(&store).expect("checkpoint WAL");
    assert_eq!(wal.busy, 0, "WAL checkpoint must not encounter busy writer");
}

/// Streams a synthetic ChatGPT export larger than the 128 MiB whole-file limit to
/// disk. The bulk is hidden tool output, which the importer reads but drops, so
/// the test exercises input size without a huge database.
fn write_oversized_chatgpt_export(dir: &std::path::Path, count: usize) -> std::path::PathBuf {
    use std::io::Write as _;

    let padding = "x".repeat(MAX_IMPORT_BYTES / count + 1);
    let path = dir.join("conversations.json");
    let mut out = std::io::BufWriter::new(std::fs::File::create(&path).expect("create export"));
    for i in 0..count {
        let (user, tool, asst) = (format!("u-{i}"), format!("t-{i}"), format!("a-{i}"));
        let node = |parent: Option<&str>, child: Option<&str>, role: &str, text: &str| {
            json!({
                "parent": parent,
                "children": child.into_iter().collect::<Vec<_>>(),
                "message": {
                    "author": { "role": role },
                    "create_time": 1_700_000_000.0 + i as f64,
                    "content": { "content_type": "text", "parts": [text] }
                }
            })
        };
        let conversation = json!({
            "conversation_id": format!("large-{i}"),
            "title": format!("Large #{i}"),
            "create_time": 1_700_000_000.0 + i as f64,
            "current_node": asst,
            "mapping": {
                user.clone(): node(None, Some(&tool), "user", &format!("Question {i}")),
                tool.clone(): node(Some(&user), Some(&asst), "tool", &padding),
                asst: node(Some(&tool), None, "assistant", &format!("Answer {i}")),
            }
        });
        out.write_all(if i == 0 { b"[" } else { b"," })
            .expect("write separator");
        serde_json::to_writer(&mut out, &conversation).expect("write conversation");
    }
    out.write_all(b"]").expect("close array");
    out.flush().expect("flush export");
    let size = std::fs::metadata(&path).expect("export metadata").len();
    assert!(
        size > MAX_IMPORT_BYTES as u64,
        "export is only {size} bytes"
    );
    path
}

const OVERSIZED_EXPORT_CONVERSATIONS: usize = 400;

/// Waits for the first `ImportAuto` progress notification, failing on any error.
async fn wait_for_import_progress(rx: &mut shale_app::CoreEventReceiver) {
    recv_until(rx, Duration::from_secs(60), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Info,
            title,
            ..
        } if title == "Importing ChatGPT Export" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("ImportAuto failed: {message}"),
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn import_auto_streams_chatgpt_export_above_whole_file_limit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let export_path = write_oversized_chatgpt_export(dir.path(), OVERSIZED_EXPORT_CONVERSATIONS);
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), secrets.clone()).expect("open file store"),
    );
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::ImportAuto {
            source_path: export_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .expect("send import");

    wait_for_import_progress(&mut rx).await;
    let summary = recv_until(&mut rx, Duration::from_secs(120), |ev| match ev {
        CoreEvent::ImportCompleted { summary } => Some(summary),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("ImportAuto failed: {message}"),
        _ => None,
    })
    .await;
    let expected = OVERSIZED_EXPORT_CONVERSATIONS as u64;
    assert_eq!(summary.format, "ChatGPT");
    assert_eq!(summary.conversations_imported, expected);
    assert_eq!(summary.messages_imported, expected * 2);
    assert_eq!(summary.skipped, 0);

    handle.shutdown_and_wait().await;
}

#[tokio::test]
async fn cancelling_import_auto_keeps_committed_chatgpt_conversations_consistent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let export_path = write_oversized_chatgpt_export(dir.path(), OVERSIZED_EXPORT_CONVERSATIONS);
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), secrets.clone()).expect("open file store"),
    );
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::ImportAuto {
            source_path: export_path.to_string_lossy().into_owned(),
            expected_file: None,
        })
        .expect("send import");
    wait_for_import_progress(&mut rx).await;

    // Engine shutdown is what cancels tracked background tasks.
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown_and_wait())
        .await
        .expect("shutdown must stop the import between conversations");

    let mut cancelled_notice = false;
    while let Ok(ev) = rx.try_recv() {
        if let CoreEvent::Notification { title, message, .. } = ev {
            cancelled_notice |=
                title == "Import Cancelled" && message.contains("partially imported");
        }
    }
    assert!(cancelled_notice, "expected a partial-import notification");

    let committed = store.list_conversations().expect("list conversations");
    assert!(
        (25..OVERSIZED_EXPORT_CONVERSATIONS).contains(&committed.len()),
        "expected a partial import, got {} conversations",
        committed.len()
    );
    for conversation in &committed {
        let tree = store.load_tree(conversation.id).expect("load tree");
        assert_eq!(tree.len(), 2, "every committed conversation is complete");
    }

    // Running the same import again picks up exactly where it stopped.
    let resumed = store
        .import_auto_path(&export_path, shale_store::ImportOptions::default())
        .expect("resume import");
    assert_eq!(resumed.skipped, committed.len() as u64);
    assert_eq!(
        resumed.conversations_imported,
        (OVERSIZED_EXPORT_CONVERSATIONS - committed.len()) as u64
    );
}
