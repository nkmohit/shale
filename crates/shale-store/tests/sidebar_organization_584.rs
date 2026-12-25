//! Integration tests for issue #584 sidebar organization persistence.
//!
//! Covers folder reordering, nested folders with cycle and depth prevention,
//! conversation archive/unarchive, normalized tags CRUD + indexed filtering,
//! atomic bulk operations, JSON export/import compatibility, and salvage repair.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use rusqlite::Connection;
use shale_core::{
    Conversation, ConversationTree, Folder, FolderId, MAX_FOLDER_DEPTH, Message, UnsentDraft,
};
use shale_store::{
    MemorySecretStore, Store, StoreError, export_conversation_json, salvage_database,
};
use tempfile::tempdir;

fn open_memory() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap()
}

#[test]
fn reorder_folders_is_atomic_and_rolls_back_on_missing_id() {
    let store = open_memory();
    let a = Folder::new("Alpha", 0);
    let b = Folder::new("Beta", 1);
    let c = Folder::new("Gamma", 2);
    store.create_folder(&a).unwrap();
    store.create_folder(&b).unwrap();
    store.create_folder(&c).unwrap();

    store.reorder_folders(&[c.id, a.id, b.id]).unwrap();
    let ordered: Vec<_> = store
        .list_folders()
        .unwrap()
        .into_iter()
        .map(|f| (f.id, f.sort_order))
        .collect();
    assert_eq!(ordered, vec![(c.id, 0), (a.id, 1), (b.id, 2)]);

    // A missing folder ID aborts the whole transaction, preserving the prior order.
    let err = store
        .reorder_folders(&[b.id, FolderId::new(), a.id])
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }));
    let unchanged: Vec<_> = store
        .list_folders()
        .unwrap()
        .into_iter()
        .map(|f| (f.id, f.sort_order))
        .collect();
    assert_eq!(unchanged, vec![(c.id, 0), (a.id, 1), (b.id, 2)]);
}

#[test]
fn nested_folders_enforce_cycles_and_max_depth_and_unparent_on_delete() {
    let store = open_memory();
    let mut chain = Vec::new();
    for level in 0..MAX_FOLDER_DEPTH {
        let mut f = Folder::new(format!("L{}", level + 1), level as i32);
        if let Some(prev) = chain.last() {
            f.parent_id = Some(*prev);
        }
        store.create_folder(&f).unwrap();
        chain.push(f.id);
    }

    // Creating a folder beyond MAX_FOLDER_DEPTH is rejected.
    let mut too_deep = Folder::new("TooDeep", 99);
    too_deep.parent_id = chain.last().copied();
    let err = store.create_folder(&too_deep).unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));

    // Self-parenting is rejected.
    let err = store.move_folder(chain[0], Some(chain[0])).unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));

    // Multi-hop ancestor cycle (moving root under deepest descendant) is rejected.
    let err = store
        .move_folder(chain[0], Some(chain[MAX_FOLDER_DEPTH - 1]))
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));

    // Moving a 2-level subtree under level 3 would exceed MAX_FOLDER_DEPTH (=4).
    let sub_root = Folder::new("SubRoot", 10);
    let mut sub_child = Folder::new("SubChild", 11);
    sub_child.parent_id = Some(sub_root.id);
    store.create_folder(&sub_root).unwrap();
    store.create_folder(&sub_child).unwrap();
    let err = store.move_folder(sub_root.id, Some(chain[2])).unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));

    // Moving that 2-level subtree under level 2 yields depth 4, which succeeds.
    store.move_folder(sub_root.id, Some(chain[1])).unwrap();
    let loaded = store
        .list_folders()
        .unwrap()
        .into_iter()
        .find(|f| f.id == sub_root.id)
        .unwrap();
    assert_eq!(loaded.parent_id, Some(chain[1]));

    // Deleting a parent folder unparents its direct children (ON DELETE SET NULL).
    assert!(store.delete_folder(chain[1]).unwrap());
    let folders = store.list_folders().unwrap();
    let after_child = folders.iter().find(|f| f.id == chain[2]).unwrap();
    assert_eq!(after_child.parent_id, None);
    let after_sub = folders.iter().find(|f| f.id == sub_root.id).unwrap();
    assert_eq!(after_sub.parent_id, None);
}

#[test]
fn archive_unarchive_and_tag_crud_and_filtering_work() {
    let store = open_memory();
    let c1 = Conversation::new("Active Rust");
    let c2 = Conversation::new("Old Rust");
    let c3 = Conversation::new("Plain Chat");
    store.create_conversation(&c1).unwrap();
    store.create_conversation(&c2).unwrap();
    store.create_conversation(&c3).unwrap();

    // Archive c2 and verify active/archived lists.
    store.set_conversation_archived(c2.id, true).unwrap();
    let active_ids: Vec<_> = store
        .list_active_conversations()
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert!(active_ids.contains(&c1.id));
    assert!(active_ids.contains(&c3.id));
    assert!(!active_ids.contains(&c2.id));

    let archived_ids: Vec<_> = store
        .list_archived_conversations()
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(archived_ids, vec![c2.id]);

    // Tags normalize, deduplicate, sort, and power list_tags + list_conversations_by_tag.
    let tags = store.add_conversation_tag(c1.id, "  #Rust Lang ").unwrap();
    assert_eq!(tags, vec!["rust-lang"]);
    let tags = store.add_conversation_tag(c1.id, "rust lang").unwrap();
    assert_eq!(tags, vec!["rust-lang"]);
    store.add_conversation_tag(c1.id, "AI").unwrap();
    store.add_conversation_tag(c2.id, "RUST-LANG").unwrap();

    assert_eq!(
        store.list_tags().unwrap(),
        vec![("ai".to_owned(), 1), ("rust-lang".to_owned(), 2)]
    );
    let rust_ids: Vec<_> = store
        .list_conversations_by_tag("#rust-lang")
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(rust_ids.len(), 2);
    assert!(rust_ids.contains(&c1.id));
    assert!(rust_ids.contains(&c2.id));

    let after_rm = store.remove_conversation_tag(c1.id, "AI").unwrap();
    assert_eq!(after_rm, vec!["rust-lang"]);
    assert_eq!(
        store.get_conversation_summary(c1.id).unwrap().tags,
        vec!["rust-lang"]
    );

    // Deleting a conversation cascades its conversation_tags entries away.
    assert!(store.delete_conversation(c2.id).unwrap());
    assert_eq!(
        store.list_tags().unwrap(),
        vec![("rust-lang".to_owned(), 1)]
    );

    // Unarchiving restores to active list.
    store.set_conversation_archived(c1.id, true).unwrap();
    store.set_conversation_archived(c1.id, false).unwrap();
    assert!(
        store
            .list_active_conversations()
            .unwrap()
            .iter()
            .any(|c| c.id == c1.id)
    );
}

#[test]
fn bulk_move_pin_archive_and_delete_run_in_one_transaction() {
    let store = open_memory();
    let mut folder = Folder::new("Project", 0);
    folder.instructions = Some("Be concise".to_owned());
    store.create_folder(&folder).unwrap();

    let c1 = Conversation::new("One");
    let c2 = Conversation::new("Two");
    let c3 = Conversation::new("Three");
    for c in [&c1, &c2, &c3] {
        store.create_conversation(c).unwrap();
    }

    // Missing target folder fails without moving anything.
    let err = store
        .bulk_move_conversations_to_folder(&[c1.id, c2.id], Some(FolderId::new()))
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }));
    assert_eq!(store.get_conversation(c1.id).unwrap().folder_id, None);

    // Bulk move copies folder instructions and moves all specified IDs.
    let moved = store
        .bulk_move_conversations_to_folder(&[c1.id, c2.id, c1.id], Some(folder.id))
        .unwrap();
    assert_eq!(moved, 2);
    for id in [c1.id, c2.id] {
        let loaded = store.get_conversation(id).unwrap();
        assert_eq!(loaded.folder_id, Some(folder.id));
        assert!(loaded.folder_context.is_some());
    }
    assert_eq!(store.get_conversation(c3.id).unwrap().folder_id, None);

    // Bulk pin & archive.
    assert_eq!(
        store
            .bulk_set_conversations_pinned(&[c1.id, c2.id], true)
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .bulk_set_conversations_archived(&[c2.id, c3.id], true)
            .unwrap(),
        2
    );
    assert!(store.get_conversation(c1.id).unwrap().pinned);
    assert!(!store.get_conversation(c1.id).unwrap().archived);
    assert!(store.get_conversation(c2.id).unwrap().pinned);
    assert!(store.get_conversation(c2.id).unwrap().archived);

    // Bulk delete removes selected rows and their drafts.
    store
        .save_composer_draft(
            Some(c1.id),
            &UnsentDraft {
                text: "unsent".into(),
                attachments: Vec::new(),
            },
            false,
        )
        .unwrap();
    let deleted = store
        .bulk_delete_conversations(&[c1.id, c2.id, c1.id])
        .unwrap();
    assert_eq!(deleted, vec![c1.id, c2.id]);
    assert!(!store.conversation_exists(c1.id).unwrap());
    assert!(!store.conversation_exists(c2.id).unwrap());
    assert!(store.conversation_exists(c3.id).unwrap());
    assert!(store.composer_draft(Some(c1.id)).unwrap().is_empty());
}

#[test]
fn export_json_and_salvage_preserve_archived_tags_and_folder_links() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("source.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap();

    let f_root = Folder::new("Root", 0);
    let mut f_child = Folder::new("Child", 1);
    f_child.parent_id = Some(f_root.id);
    store.create_folder(&f_root).unwrap();
    store.create_folder(&f_child).unwrap();

    let mut conv = Conversation::new("Tagged Archived");
    conv.archived = true;
    conv.tags = vec!["Alpha".to_owned(), "  #Beta ".to_owned()];
    conv.folder_id = Some(f_child.id);
    let mut tree = ConversationTree::new(conv.clone());
    tree.insert_message(Message::user(conv.id, None, "hello"))
        .unwrap();
    store.save_tree(&tree).unwrap();

    let json = export_conversation_json(&tree).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["conversation"]["archived"], true);
    assert_eq!(
        parsed["conversation"]["tags"],
        serde_json::json!(["Alpha", "  #Beta "])
    );

    drop(store);

    // Inject a corrupted cycle, dangling parent, dangling tag, and stale tags_json, then salvage.
    let conn = Connection::open(&db_path).unwrap();
    let f_cyc_a = Folder::new("CycA", 2);
    let f_cyc_b = Folder::new("CycB", 3);
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO folders (id, name, sort_order, parent_id) VALUES (?1, 'CycA', 2, ?2), (?2, 'CycB', 3, ?1)",
        rusqlite::params![f_cyc_a.id.to_string(), f_cyc_b.id.to_string()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_tags (conversation_id, tag) VALUES (?1, 'orphan')",
        rusqlite::params![Conversation::new("ghost").id.to_string()],
    )
    .unwrap();
    conn.execute(
        "UPDATE conversations SET tags_json = '[]' WHERE id = ?1",
        rusqlite::params![conv.id.to_string()],
    )
    .unwrap();
    drop(conn);

    let work_dir = tempdir().unwrap();
    let salvaged = salvage_database(&db_path, work_dir.path()).unwrap();
    let repaired = Store::open(&salvaged.path, Arc::new(MemorySecretStore::new())).unwrap();

    let folders = repaired.list_folders().unwrap();
    let cyc_a = folders.iter().find(|f| f.id == f_cyc_a.id).unwrap();
    let cyc_b = folders.iter().find(|f| f.id == f_cyc_b.id).unwrap();
    assert!(
        cyc_a.parent_id.is_none() || cyc_b.parent_id.is_none(),
        "salvage must break multi-node folder cycles"
    );
    let loaded_child = folders.iter().find(|f| f.id == f_child.id).unwrap();
    assert_eq!(loaded_child.parent_id, Some(f_root.id));

    let loaded_conv = repaired.get_conversation_summary(conv.id).unwrap();
    assert!(loaded_conv.archived);
    assert_eq!(loaded_conv.tags, vec!["alpha", "beta"]);
    assert_eq!(
        repaired.list_tags().unwrap(),
        vec![("alpha".to_owned(), 1), ("beta".to_owned(), 1)]
    );
}

#[test]
fn reorder_folders_rejects_duplicates_and_tags_reject_twenty_first() {
    let dir = tempdir().unwrap();
    let store = Store::open(
        dir.path().join("shale.db"),
        Arc::new(MemorySecretStore::new()),
    )
    .unwrap();
    let f1 = Folder::new("One", 0);
    let f2 = Folder::new("Two", 1);
    store.create_folder(&f1).unwrap();
    store.create_folder(&f2).unwrap();
    let err = store.reorder_folders(&[f1.id, f1.id]).unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));

    let conv = Conversation::new("Full tags");
    store.create_conversation(&conv).unwrap();
    for i in 0..shale_core::MAX_TAGS_PER_CONVERSATION {
        store
            .add_conversation_tag(conv.id, &format!("t{i:02}"))
            .unwrap();
    }
    let err = store.add_conversation_tag(conv.id, "aaa").unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));
    let loaded = store.get_conversation(conv.id).unwrap();
    assert_eq!(loaded.tags.len(), shale_core::MAX_TAGS_PER_CONVERSATION);
    assert!(!loaded.tags.contains(&"aaa".to_owned()));
    assert!(loaded.tags.contains(&"t19".to_owned()));
}

#[test]
fn salvage_cycle_breaker_keeps_non_cycle_ancestor_links() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("cycle.db");
    drop(Store::open(&db_path, Arc::new(MemorySecretStore::new())).unwrap());

    let f_cyc_a = Folder::new("CycA", 0);
    let f_cyc_b = Folder::new("CycB", 1);
    let f_lead = Folder::new("LeadIn", 2);
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute(
        "INSERT INTO folders (id, name, sort_order, parent_id) VALUES
         (?1, 'CycA', 0, ?2),
         (?2, 'CycB', 1, ?1),
         (?3, 'LeadIn', 2, ?1)",
        rusqlite::params![
            f_cyc_a.id.to_string(),
            f_cyc_b.id.to_string(),
            f_lead.id.to_string()
        ],
    )
    .unwrap();
    drop(conn);

    let work_dir = tempdir().unwrap();
    let salvaged = salvage_database(&db_path, work_dir.path()).unwrap();
    let repaired = Store::open(&salvaged.path, Arc::new(MemorySecretStore::new())).unwrap();
    let folders = repaired.list_folders().unwrap();
    let cyc_a = folders.iter().find(|f| f.id == f_cyc_a.id).unwrap();
    let cyc_b = folders.iter().find(|f| f.id == f_cyc_b.id).unwrap();
    let lead = folders.iter().find(|f| f.id == f_lead.id).unwrap();
    assert!(cyc_a.parent_id.is_none() || cyc_b.parent_id.is_none());
    assert_eq!(lead.parent_id, Some(f_cyc_a.id));
}
