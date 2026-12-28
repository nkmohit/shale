//! A panicking background task must leave a crash report and a notification
//! while the engine keeps working (issue 438).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use shale_app::diagnostics::{RotatingLog, install_panic_hook};
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{AppCommand, CoreEvent, NotificationLevel, SecretStore, WindowId};
use shale_store::{MemorySecretStore, Store};

async fn wait_for<T>(
    events: &mut CoreEventReceiver,
    mut select: impl FnMut(CoreEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(found) = select(events.recv().await.expect("engine is running")) {
                return found;
            }
        }
    })
    .await
    .expect("expected event before timeout")
}

// The panic hook is process-wide, so this file holds a single test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_panic_is_reported_without_its_message_and_engine_survives() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(RotatingLog::open(dir.path()).expect("open log"));
    install_panic_hook(Some(Arc::clone(&log)));

    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));
    let config = EngineConfig {
        auto_detect_local: false,
        ..EngineConfig::default()
    };
    let (engine, mut events) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, config);

    // A panic that its caller handles is neither reported nor announced. The search below for
    // a crash report, and the wait for the first notification, would otherwise find this one.
    let handled = tokio::task::spawn_blocking(|| {
        shale_core::catch_expected_panic(|| panic!("parser gave up")).is_none()
    });
    assert!(handled.await.expect("the panic is caught"));
    let has_crash_report = std::fs::read_dir(dir.path())
        .expect("read log dir")
        .any(|entry| {
            let name = entry.expect("dir entry").file_name();
            name.to_string_lossy().starts_with("crash-")
        });
    assert!(!has_crash_report, "a handled panic is not a crash");
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(&event, CoreEvent::Notification { title, .. } if title == "Background Task Failed"),
            "{event:?}"
        );
    }

    let conversation_text = "the user's private words".to_owned();
    let task = tokio::task::spawn_blocking(move || panic!("cannot parse {conversation_text}"));
    assert!(task.await.is_err_and(|err| err.is_panic()));

    let message = wait_for(&mut events, |event| match event {
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } if title == "Background Task Failed" => Some(message),
        _ => None,
    })
    .await;

    let report_path = std::fs::read_dir(dir.path())
        .expect("read log dir")
        .map(|entry| entry.expect("dir entry").path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("crash-"))
        })
        .expect("crash report written");
    assert!(
        message.contains(&report_path.display().to_string()),
        "{message}"
    );

    let report = std::fs::read_to_string(&report_path).expect("read crash report");
    let log_text = std::fs::read_to_string(log.path()).expect("read log");
    for text in [&report, &log_text] {
        assert!(text.contains("panic_reporting_438.rs"), "{text}");
        assert!(!text.contains("private words"), "{text}");
    }
    assert!(report.contains("Backtrace:"), "{report}");

    // The engine still answers commands after the panic.
    engine
        .send(AppCommand::SearchConversations {
            window_id: WindowId::new(),
            request_seq: 1,
            query: "anything".into(),
            limit: 5,
            role: None,
            has_code: false,
            sort: shale_core::SearchSort::Relevance,
            group_by_conversation: false,
            offset: 0,
            archived: shale_core::SearchArchivedScope::Exclude,
            tag: None,
            folder_id: None,
        })
        .expect("engine accepts commands");
    wait_for(&mut events, |event| {
        matches!(event, CoreEvent::SearchResults { .. }).then_some(())
    })
    .await;
    engine.shutdown_and_wait().await;
}
