//! The engine finishes a pending search index update in the background and says so (#398).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{AppCommand, Conversation, CoreEvent, Message};
use shale_store::{MemorySecretStore, Store};
use shale_ui::ShaleUiState;
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_search_reindex_runs_after_startup_and_notifies() {
    finish_pending_reindex(false).await;
}

/// An engine started by `shale --quick-ask` leaves the update out, but it can become the
/// only one when later launches join it (#436).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_search_reindex_runs_when_a_window_joins_a_quick_ask_engine() {
    finish_pending_reindex(true).await;
}

async fn finish_pending_reindex(quick_ask_mode: bool) {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("reindex.db");
    {
        let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
        let conv = Conversation::new("CJK");
        store.create_conversation(&conv).unwrap();
        store
            .insert_messages(&[Message::user(conv.id, None, "我喜欢用Rust编程")])
            .unwrap();
    }
    // Put the index back into the state that an update from schema version 8 leaves behind.
    Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "UPDATE messages_fts SET content = replace(content, ' ', '');
             INSERT INTO app_settings (key, value)
             SELECT 'search.unspaced_reindex_before', MAX(seq) + 1 FROM messages;",
        )
        .unwrap();

    let store = Arc::new(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());
    assert!(store.search_messages("编程", 10).unwrap().0.is_empty());

    let config = EngineConfig {
        auto_detect_local: false,
        quick_ask_mode,
        ..EngineConfig::default()
    };
    let (handle, mut event_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::new(MemorySecretStore::new()),
        config,
    );

    // A window searches right away and then only follows the engine's events.
    let mut ui = ShaleUiState::default();
    handle
        .send(ui.begin_global_search("编程".to_owned(), 50))
        .unwrap();
    if quick_ask_mode {
        handle.send(AppCommand::SyncWindowState).unwrap();
    }
    let mut announced_incomplete = false;

    let mut titles = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while titles.last().map(String::as_str) != Some("Search Index Updated") {
            let event = event_rx.recv().await.unwrap();
            if let CoreEvent::Notification { title, .. } = &event {
                titles.push(title.clone());
            }
            if ui.apply_core_event(event).repeat_global_search {
                handle.send(ui.repeat_global_search(50)).unwrap();
            }
            announced_incomplete |= ui.search_incomplete_notice().is_some();
        }
        while ui.search_hits.is_empty() || ui.search_incomplete_notice().is_some() {
            let event = event_rx.recv().await.unwrap();
            if ui.apply_core_event(event).repeat_global_search {
                handle.send(ui.repeat_global_search(50)).unwrap();
            }
        }
    })
    .await
    .expect("the search index update should finish");
    assert!(announced_incomplete);
    assert_eq!(ui.search_hits.len(), 1);
    assert!(titles.iter().any(|t| t == "Updating Search Index"));
    assert_eq!(store.search_messages("编程", 10).unwrap().0.len(), 1);
    handle.shutdown();
}
