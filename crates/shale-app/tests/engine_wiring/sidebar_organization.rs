//! End-to-end engine tests for issue #584 sidebar organization commands.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sidebar_organization_commands_dispatch_and_update_events() {
    let dir = tempdir().unwrap();
    let export_dir = dir.path().join("exports");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(dir.path().join("shale.db"), secrets.clone()).unwrap());
    let mut cfg = base_test_config();
    cfg.export_dir_override = Some(export_dir.clone());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    // Create 3 folders: A, B, C.
    for name in ["Alpha", "Beta", "Gamma"] {
        handle
            .send(AppCommand::CreateFolder { name: name.into() })
            .unwrap();
    }
    let (fa, fb, fc) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. } if folders.len() == 3 => Some((
            folders.iter().find(|f| f.name == "Alpha")?.id,
            folders.iter().find(|f| f.name == "Beta")?.id,
            folders.iter().find(|f| f.name == "Gamma")?.id,
        )),
        _ => None,
    })
    .await;

    // Reorder folders atomically: Gamma, Alpha, Beta.
    handle
        .send(AppCommand::ReorderFolders {
            ordered_ids: vec![fc, fa, fb],
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. } => {
            let ids: Vec<_> = folders.iter().map(|f| f.id).collect();
            (ids == vec![fc, fa, fb]).then_some(())
        }
        _ => None,
    })
    .await;

    // Nest Alpha under Gamma, then reject moving Gamma under Alpha (cycle).
    handle
        .send(AppCommand::MoveFolder {
            folder_id: fa,
            parent_id: Some(fc),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { folders, .. }
            if folders
                .iter()
                .any(|f| f.id == fa && f.parent_id == Some(fc)) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::MoveFolder {
            folder_id: fc,
            parent_id: Some(fa),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            ..
        } if title == "Cannot Move Folder" => Some(()),
        _ => None,
    })
    .await;

    // Create 2 conversations.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("First Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let c1 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. }
            if tree.conversation().title == "First Chat" =>
        {
            Some(tree.conversation().id)
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Second Chat".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let c2 = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. }
            if tree.conversation().title == "Second Chat" =>
        {
            Some(tree.conversation().id)
        }
        _ => None,
    })
    .await;

    // Archive + tag add/remove on c1.
    handle
        .send(AppCommand::ArchiveConversation {
            conversation_id: c1,
            archived: true,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == c1 && conversation.archived =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::AddConversationTag {
            conversation_id: c1,
            tag: "  #Release Prep ".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == c1 && conversation.tags == vec!["release-prep"] =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RemoveConversationTag {
            conversation_id: c1,
            tag: "release-prep".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation }
            if conversation.id == c1 && conversation.tags.is_empty() =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Bulk move, pin, archive (unarchive), export, delete.
    handle
        .send(AppCommand::BulkMoveConversationsToFolder {
            conversation_ids: vec![c1, c2],
            folder_id: Some(fb),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. }
            if conversations
                .iter()
                .filter(|c| (c.id == c1 || c.id == c2) && c.folder_id == Some(fb))
                .count()
                == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::BulkPinConversations {
            conversation_ids: vec![c1, c2],
            pinned: true,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. }
            if conversations
                .iter()
                .filter(|c| (c.id == c1 || c.id == c2) && c.pinned)
                .count()
                == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::BulkArchiveConversations {
            conversation_ids: vec![c1, c2],
            archived: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationsLoaded { conversations, .. }
            if conversations
                .iter()
                .filter(|c| (c.id == c1 || c.id == c2) && !c.archived)
                .count()
                == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![c1, c2],
            format: ExportFormat::Markdown,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            message,
        } if title == "Bulk export complete" && message.contains("2 chats") => Some(()),
        _ => None,
    })
    .await;
    let export_entries: Vec<_> = std::fs::read_dir(&export_dir)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        export_entries.len(),
        1,
        "bulk export must write into one dedicated subfolder"
    );
    let batch_dir = export_entries[0].path();
    assert!(batch_dir.is_dir());
    assert_eq!(std::fs::read_dir(&batch_dir).unwrap().count(), 2);

    // Partial failure logs/surfaces the first error reason instead of swallowing it.
    let missing_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: vec![c1, missing_id],
            format: ExportFormat::Markdown,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Bulk export finished with errors"
            && message.contains("failed 1")
            && message.contains("First error:") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Selection above MAX_BULK_EXPORT_CONVERSATIONS (500) is refused upfront.
    let too_many: Vec<_> = (0..501)
        .map(|_| shale_core::ConversationId::new())
        .collect();
    handle
        .send(AppCommand::BulkExportConversations {
            conversation_ids: too_many,
            format: ExportFormat::Markdown,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } if title == "Selection too large to export" && message.contains("500") => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::BulkDeleteConversations {
            conversation_ids: vec![c1, c2],
        })
        .unwrap();
    let mut deleted = Vec::new();
    while deleted.len() < 2 {
        let id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationDeleted { conversation_id } => Some(conversation_id),
            _ => None,
        })
        .await;
        deleted.push(id);
    }
    assert!(deleted.contains(&c1) && deleted.contains(&c2));
    assert_eq!(store.list_conversations().unwrap().len(), 0);

    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_conversation_tag_at_limit_emits_warning_notification() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let conversation = shale_core::Conversation::new("Tagged Chat");
    store.create_conversation(&conversation).unwrap();
    let initial_tags: Vec<String> = (0..shale_core::MAX_TAGS_PER_CONVERSATION)
        .map(|i| format!("tag-{i:02}"))
        .collect();
    store
        .set_conversation_tags(conversation.id, &initial_tags)
        .unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::AddConversationTag {
            conversation_id: conversation.id,
            tag: "overflow-tag".into(),
        })
        .unwrap();
    let (level, title, message) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level,
            title,
            message,
        } => Some((level, title, message)),
        _ => None,
    })
    .await;
    assert_eq!(level, NotificationLevel::Warning);
    assert_eq!(title, "Cannot Add Tag");
    assert!(
        message.contains(&shale_core::MAX_TAGS_PER_CONVERSATION.to_string()),
        "{message}"
    );

    let loaded = store.get_conversation(conversation.id).unwrap();
    assert_eq!(loaded.tags.len(), shale_core::MAX_TAGS_PER_CONVERSATION);
    assert!(!loaded.tags.contains(&"overflow-tag".to_owned()));

    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_search_engine_enforces_archived_tag_folder_subtree_and_group_expansion() {
    use shale_core::{Conversation, Folder, Message, SearchArchivedScope, SearchSort, WindowId};

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());

    let root = Folder::new("Root", 0);
    let mut child = Folder::new("Child", 0);
    child.parent_id = Some(root.id);
    let other = Folder::new("Other", 1);
    store.create_folder(&root).unwrap();
    store.create_folder(&child).unwrap();
    store.create_folder(&other).unwrap();

    let mut active = Conversation::new("Active Chat");
    active.folder_id = Some(child.id);
    active.tags = vec!["rust".into()];
    store.create_conversation(&active).unwrap();
    store
        .insert_message(&Message::user(active.id, None, "topaz active needle"))
        .unwrap();

    let mut archived = Conversation::new("Archived Chat");
    archived.folder_id = Some(child.id);
    archived.archived = true;
    archived.tags = vec!["rust".into()];
    store.create_conversation(&archived).unwrap();
    store
        .insert_message(&Message::user(archived.id, None, "topaz archived one"))
        .unwrap();
    store
        .insert_message(&Message::user(archived.id, None, "topaz archived two"))
        .unwrap();

    let mut outside = Conversation::new("Outside Chat");
    outside.folder_id = Some(other.id);
    outside.tags = vec!["rust".into()];
    store.create_conversation(&outside).unwrap();
    store
        .insert_message(&Message::user(outside.id, None, "topaz outside needle"))
        .unwrap();

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let window_id = WindowId::new();

    // 1. Folder subtree (root -> child) + tag + Exclude archived returns only `active`.
    handle
        .send(AppCommand::SearchConversations {
            window_id,
            request_seq: 1,
            query: "topaz".into(),
            limit: 50,
            role: None,
            has_code: false,
            sort: SearchSort::Relevance,
            group_by_conversation: false,
            offset: 0,
            archived: SearchArchivedScope::Exclude,
            tag: Some("rust".into()),
            folder_id: Some(root.id),
        })
        .unwrap();
    let hits = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults {
            request_seq: 1,
            hits,
            ..
        } => Some(hits),
        _ => None,
    })
    .await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, active.id);
    assert!(!hits[0].archived);
    assert_eq!(hits[0].folder_id, Some(child.id));
    assert_eq!(hits[0].tags, vec!["rust"]);

    // 2. Grouped search with `Only` archived returns `archived` with `more_in_conversation == 1`,
    //    and expanding `SearchConversationHits` with `Only` returns both archived messages!
    handle
        .send(AppCommand::SearchConversations {
            window_id,
            request_seq: 2,
            query: "topaz".into(),
            limit: 50,
            role: None,
            has_code: false,
            sort: SearchSort::Relevance,
            group_by_conversation: true,
            offset: 0,
            archived: SearchArchivedScope::Only,
            tag: Some("rust".into()),
            folder_id: Some(root.id),
        })
        .unwrap();
    let grouped = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults {
            request_seq: 2,
            hits,
            ..
        } => Some(hits),
        _ => None,
    })
    .await;
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].conversation_id, archived.id);
    assert!(grouped[0].archived);
    assert_eq!(grouped[0].more_in_conversation, 1);

    handle
        .send(AppCommand::SearchConversationHits {
            window_id,
            request_seq: 2,
            group_seq: 1,
            query: "topaz".into(),
            conversation_id: archived.id,
            limit: 50,
            offset: 0,
            role: None,
            has_code: false,
            sort: SearchSort::Relevance,
            archived: SearchArchivedScope::Only,
            tag: Some("rust".into()),
            folder_id: Some(root.id),
        })
        .unwrap();
    let expanded = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchConversationHits {
            group_seq: 1,
            conversation_id,
            hits,
            ..
        } if conversation_id == archived.id => Some(hits),
        _ => None,
    })
    .await;
    assert_eq!(expanded.len(), 2);
    assert!(expanded.iter().all(|h| h.archived));

    handle.shutdown_and_wait().await;
}
