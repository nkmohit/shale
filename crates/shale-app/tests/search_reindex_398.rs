//! The engine finishes a pending search index update in the background and says so (#398).

use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{Conversation, CoreEvent, Message};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_search_reindex_runs_after_startup_and_notifies() {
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
        ..EngineConfig::default()
    };
    let (handle, mut event_rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::new(MemorySecretStore::new()),
        config,
    );

    let mut titles = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while titles.last().map(String::as_str) != Some("Search Index Updated") {
            if let CoreEvent::Notification { title, .. } = event_rx.recv().await.unwrap() {
                titles.push(title);
            }
        }
    })
    .await
    .expect("the search index update should finish");
    assert!(titles.iter().any(|t| t == "Updating Search Index"));
    assert_eq!(store.search_messages("编程", 10).unwrap().0.len(), 1);
    handle.shutdown();
}
