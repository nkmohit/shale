//! Per-conversation knowledge folder selection (#460).

use super::*;
use shale_core::{ConversationId, ConversationTree};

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
        .set_conversation_knowledge_folder(first, &alpha, Some(false))
        .unwrap();
    assert_eq!(retrieved_paths(&store, first), ["beta.md"]);
    assert_eq!(retrieved_paths(&store, second), ["alpha.md", "beta.md"]);
    assert!(store.get_knowledge_folder(&alpha).unwrap().enabled);

    // A conversation can use a folder that is off by default.
    store.toggle_knowledge_folder(&beta, false).unwrap();
    store
        .set_conversation_knowledge_folder(second, &beta, Some(true))
        .unwrap();
    assert!(retrieved_paths(&store, first).is_empty());
    assert_eq!(retrieved_paths(&store, second), ["alpha.md", "beta.md"]);

    // A choice equal to the current default is still stored, so a later change of
    // the default cannot widen what the conversation searches.
    store
        .set_conversation_knowledge_folder(first, &beta, Some(false))
        .unwrap();
    store.toggle_knowledge_folder(&beta, true).unwrap();
    assert!(retrieved_paths(&store, first).is_empty());
    store.toggle_knowledge_folder(&beta, false).unwrap();

    // Removing the choice makes later default changes apply again.
    store
        .set_conversation_knowledge_folder(first, &alpha, None)
        .unwrap();
    store.toggle_knowledge_folder(&alpha, false).unwrap();
    assert!(retrieved_paths(&store, first).is_empty());

    let fork = ConversationTree::new(Conversation::new("Fork"));
    store.save_fork(&fork, second).unwrap();
    assert_eq!(retrieved_paths(&store, fork.conversation().id), ["beta.md"]);

    // Deleting either side removes its overrides.
    store.delete_conversation(second).unwrap();
    let left = store.list_conversation_knowledge_overrides().unwrap();
    assert_eq!(left.len(), 2);
    assert!(left.iter().all(|o| o.conversation_id != second));
    store.remove_knowledge_folder(&beta).unwrap();
    assert!(
        store
            .list_conversation_knowledge_overrides()
            .unwrap()
            .is_empty()
    );

    assert!(matches!(
        store.set_conversation_knowledge_folder(ConversationId::new(), &alpha, Some(true)),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.set_conversation_knowledge_folder(first, "missing", Some(true)),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn a_fork_is_not_saved_without_the_folder_choices_of_its_source() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("fork.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    let (alpha, _) = index_two_folders(&store, dir.path());
    let source = new_conversation(&store);
    store
        .set_conversation_knowledge_folder(source, &alpha, Some(false))
        .unwrap();
    // Makes copying the choices fail after the fork itself was written.
    Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_copy BEFORE INSERT ON conversation_knowledge_folders
             BEGIN SELECT RAISE(ABORT, 'copy failed'); END;",
        )
        .unwrap();

    let fork = ConversationTree::new(Conversation::new("Fork"));
    assert!(store.save_fork(&fork, source).is_err());
    assert!(matches!(
        store.get_conversation(fork.conversation().id),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn upgraded_conversations_keep_retrieving_from_the_same_folders() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("upgrade.db");
    let conversation_id = ConversationId::new();
    // Build the previous schema from the migrations before this one. Rewinding a
    // current database instead would break as soon as another migration follows.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (
                 version    INTEGER PRIMARY KEY NOT NULL,
                 name       TEXT NOT NULL,
                 applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        for m in migrations::MIGRATIONS
            .iter()
            .take_while(|m| m.name != "conversation_knowledge_folders")
        {
            conn.execute_batch(m.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, 0)",
                params![m.version, m.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, 'Chat', 0, 0)",
            params![conversation_id.to_string()],
        )
        .unwrap();
        for (name, enabled) in [("alpha", true), ("beta", false)] {
            let folder_dir = dir.path().join(name);
            fs::create_dir_all(&folder_dir).unwrap();
            fs::write(
                folder_dir.join(format!("{name}.md")),
                format!("SHARED_TOKEN notes from {name}\n"),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO knowledge_folders (id, name, root_path, enabled) VALUES (?1, ?1, ?2, ?3)",
                params![
                    name,
                    fs::canonicalize(&folder_dir).unwrap().to_string_lossy(),
                    enabled
                ],
            )
            .unwrap();
        }
    }

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    for folder_id in ["alpha", "beta"] {
        store.index_knowledge_folder(folder_id).unwrap();
    }
    assert_eq!(retrieved_paths(&store, conversation_id), ["alpha.md"]);
    // The folder default still reaches the upgraded conversation, as before.
    store.toggle_knowledge_folder("beta", true).unwrap();
    assert_eq!(
        retrieved_paths(&store, conversation_id),
        ["alpha.md", "beta.md"]
    );
}
