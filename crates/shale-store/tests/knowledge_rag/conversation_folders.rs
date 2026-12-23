//! Per-conversation knowledge folder selection (#460).

use super::*;
use shale_core::ConversationId;

/// Indexes folders `alpha` and `beta`, both containing `SHARED_TOKEN`.
fn index_two_folders(store: &Store, root: &Path) -> (String, String) {
    let ids: Vec<String> = ["alpha", "beta"]
        .iter()
        .map(|name| {
            let folder_dir = root.join(name);
            fs::create_dir_all(&folder_dir).unwrap();
            fs::write(
                folder_dir.join(format!("{name}.md")),
                format!("SHARED_TOKEN notes from {name}\n"),
            )
            .unwrap();
            let folder = store.add_knowledge_folder(name, &folder_dir).unwrap();
            store.index_knowledge_folder(&folder.id).unwrap();
            folder.id
        })
        .collect();
    (ids[0].clone(), ids[1].clone())
}

fn new_conversation(store: &Store) -> ConversationId {
    let conversation = Conversation::new("Chat");
    store.create_conversation(&conversation).unwrap();
    conversation.id
}

fn retrieved_paths(store: &Store, conversation_id: ConversationId) -> Vec<String> {
    let ids = store
        .conversation_knowledge_folder_ids(conversation_id)
        .unwrap();
    let mut paths: Vec<String> = store
        .query_knowledge(Some(&ids), "SHARED_TOKEN", 10)
        .unwrap()
        .passages
        .into_iter()
        .map(|p| p.relative_path)
        .collect();
    paths.sort();
    paths
}

#[test]
fn overrides_are_isolated_follow_defaults_and_cascade() {
    let dir = tempdir().unwrap();
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    let (alpha, beta) = index_two_folders(&store, dir.path());
    let first = new_conversation(&store);
    let second = new_conversation(&store);

    store
        .set_conversation_knowledge_folder(first, &alpha, false)
        .unwrap();
    assert_eq!(retrieved_paths(&store, first), ["beta.md"]);
    assert_eq!(retrieved_paths(&store, second), ["alpha.md", "beta.md"]);
    assert!(store.get_knowledge_folder(&alpha).unwrap().enabled);

    // A conversation can use a folder that is off by default.
    store.toggle_knowledge_folder(&beta, false).unwrap();
    store
        .set_conversation_knowledge_folder(second, &beta, true)
        .unwrap();
    assert!(retrieved_paths(&store, first).is_empty());
    assert_eq!(retrieved_paths(&store, second), ["alpha.md", "beta.md"]);

    // Choosing the default again drops the override, so later default changes apply.
    store
        .set_conversation_knowledge_folder(first, &alpha, true)
        .unwrap();
    store.toggle_knowledge_folder(&alpha, false).unwrap();
    assert!(retrieved_paths(&store, first).is_empty());

    let copy = new_conversation(&store);
    store
        .copy_conversation_knowledge_overrides(second, copy)
        .unwrap();
    assert_eq!(retrieved_paths(&store, copy), ["beta.md"]);

    // Deleting either side removes its overrides.
    store.delete_conversation(second).unwrap();
    let left = store.list_conversation_knowledge_overrides().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].conversation_id, copy);
    store.remove_knowledge_folder(&beta).unwrap();
    assert!(
        store
            .list_conversation_knowledge_overrides()
            .unwrap()
            .is_empty()
    );

    assert!(matches!(
        store.set_conversation_knowledge_folder(ConversationId::new(), &alpha, true),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.set_conversation_knowledge_folder(first, "missing", true),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn upgraded_conversations_keep_retrieving_from_the_same_folders() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("upgrade.db");
    let open = || Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();

    let (conversation_id, beta) = {
        let store = open();
        let (_, beta) = index_two_folders(&store, dir.path());
        store.toggle_knowledge_folder(&beta, false).unwrap();
        (new_conversation(&store), beta)
    };
    // Rewind to the schema before per-conversation overrides existed.
    {
        let migration = migrations::MIGRATIONS
            .iter()
            .find(|m| m.name == "conversation_knowledge_folders")
            .unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("DROP TABLE conversation_knowledge_folders;")
            .unwrap();
        conn.execute(
            "DELETE FROM schema_migrations WHERE version >= ?1",
            params![migration.version],
        )
        .unwrap();
    }

    let store = open();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    assert_eq!(retrieved_paths(&store, conversation_id), ["alpha.md"]);
    // The folder default still reaches the upgraded conversation, as before.
    store.toggle_knowledge_folder(&beta, true).unwrap();
    assert_eq!(
        retrieved_paths(&store, conversation_id),
        ["alpha.md", "beta.md"]
    );
}
