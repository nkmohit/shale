//! Tests of the composer: mentions, drafts, attachments and message edits.

use shale_core::{
    ArenaColumn, ArenaSession, Attachment, AttachmentId, AttachmentKind, Conversation,
    ConversationTree, CoreEvent, IndexedFileEntry, KnowledgeIndexState, Message, MessageId,
    ModelParams, ProviderKind, WindowId,
};

use super::super::ShaleUiState;
use super::super::composer_menus::MentionEntry;
use super::super::knowledge::KnowledgeFolder;

use super::test_image;

fn mention_names(state: &mut ShaleUiState, draft: &str) -> Vec<String> {
    state.mention_trigger = shale_core::parse_mention_trigger(draft, draft.len());
    state
        .mention_entries()
        .into_iter()
        .filter_map(|entry| match entry {
            MentionEntry::AttachIndexedFile(file) => Some(file.relative_path),
            MentionEntry::AttachKnowledgeFolder { name, .. } => Some(name),
            _ => None,
        })
        .collect()
}

#[test]
fn mention_entries_ignore_unicode_case_and_normalization_form() {
    let mut state = ShaleUiState::default();
    let file = |relative_path: &str| IndexedFileEntry {
        folder_id: "docs".into(),
        folder_name: "Über".into(),
        relative_path: relative_path.into(),
        absolute_path: format!("docs/{relative_path}"),
        size_bytes: 1,
    };
    state.apply_core_event(CoreEvent::IndexedFilesLoaded {
        files: vec![
            file("Résumé.md"),
            file("cafe\u{301}.md"),
            file("ОТЧЁТ.md"),
            file("plain.md"),
        ],
    });
    state.knowledge_folders = vec![KnowledgeFolder {
        id: "docs".into(),
        name: "U\u{308}ber".into(),
        path: "docs".into(),
        indexed_files: 4,
        chunk_count: 4,
        semantic_chunk_count: None,
        enabled: true,
        index_report: None,
        index_state: KnowledgeIndexState::Ready,
        last_indexed_at: None,
        storage_bytes: None,
    }];

    assert_eq!(mention_names(&mut state, "@file résumé"), ["Résumé.md"]);
    assert_eq!(mention_names(&mut state, "@file café"), ["cafe\u{301}.md"]);
    assert_eq!(mention_names(&mut state, "@file отчёт"), ["ОТЧЁТ.md"]);
    assert_eq!(mention_names(&mut state, "@résumé"), ["Résumé.md"]);
    assert_eq!(mention_names(&mut state, "@file über").len(), 4);
    assert_eq!(mention_names(&mut state, "@file").len(), 4);
    assert_eq!(mention_names(&mut state, "@folder über"), ["U\u{308}ber"]);
    assert!(mention_names(&mut state, "@folder uber").is_empty());

    // A reload replaces the cached keys together with the files.
    state.apply_core_event(CoreEvent::IndexedFilesLoaded {
        files: vec![file("Ärger.md")],
    });
    assert_eq!(mention_names(&mut state, "@file ärger"), ["Ärger.md"]);
    assert!(mention_names(&mut state, "@file résumé").is_empty());
}

#[test]
fn message_edit_ends_when_a_reload_drops_the_target_message() {
    let conv = Conversation::new("Edit target");
    let bare_tree = ConversationTree::new(conv.clone());
    let msg = Message::user(conv.id, None, "original prompt");
    let msg_id = msg.id;
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(msg).unwrap();
    let mut state = ShaleUiState {
        active_tree: Some(tree.clone()),
        ..ShaleUiState::default()
    };

    assert_eq!(state.begin_message_edit(MessageId::new(), "draft"), None);
    assert_eq!(state.editing_message_id, None);
    assert_eq!(
        state.begin_message_edit(msg_id, "draft").as_deref(),
        Some("original prompt")
    );

    // A merge of synced changes reloads the chat although an edit is open.
    let conversation_id = tree.conversation().id;
    let synced = state.apply_core_event(CoreEvent::ConversationsSynced {
        conversation_ids: vec![conversation_id],
    });
    assert_eq!(synced.reload_conversation, Some(conversation_id));
    let kept = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    assert_eq!(kept.restore_composer_text, None);
    assert_eq!(state.editing_message_id, Some(msg_id));

    let ended = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(bare_tree),
    });
    assert_eq!(ended.restore_composer_text.as_deref(), Some("draft"));
    assert_eq!(state.editing_message_id, None);
    assert_eq!(state.end_message_edit(), None);
}

#[test]
fn url_pages_arriving_around_a_message_edit_stay_with_the_text_that_requested_them() {
    let window_id = WindowId::new();
    let page_ready = |url: &str| CoreEvent::ContextAttachmentReady {
        window_id,
        target: None,
        attachment: Attachment {
            id: AttachmentId::new(),
            name: url.into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::TextSnippet,
            size_bytes: 4,
            path: Some(url.into()),
            data_base64: Some("cGFnZQ==".into()),
            blob_sha256: None,
        },
        source_url: Some(url.into()),
    };
    let page_failed = |url: &str| CoreEvent::ContextAttachmentFailed {
        window_id,
        label: url.into(),
        error: "timed out".into(),
        source_url: Some(url.into()),
    };
    let staged = |state: &ShaleUiState| -> Vec<String> {
        state
            .composer_attachments
            .iter()
            .map(|a| a.name.clone())
            .collect()
    };
    let conv = Conversation::new("Slow pages");
    let msg = Message::user(conv.id, None, "original prompt");
    let msg_id = msg.id;
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(msg).unwrap();
    let mut state = ShaleUiState {
        window_id,
        active_tree: Some(tree),
        pending_url_fetches: vec!["draft".into(), "broken".into(), "slow".into()],
        ..ShaleUiState::default()
    };

    assert!(state.begin_message_edit(msg_id, "draft text").is_some());
    assert!(state.pending_url_fetches.is_empty());
    state.pending_url_fetches = vec!["edit".into(), "late edit".into()];
    for event in [
        page_ready("draft"),
        page_failed("broken"),
        page_ready("edit"),
    ] {
        let _ = state.apply_core_event(event);
    }
    assert_eq!(staged(&state), ["edit"]);
    assert_eq!(state.pending_url_fetches, ["late edit"]);

    // The draft gets its own page back and still waits for the slow one; the edit's
    // unfinished page is dropped with the edit.
    assert_eq!(state.end_message_edit().as_deref(), Some("draft text"));
    assert_eq!(staged(&state), ["draft"]);
    assert_eq!(state.pending_url_fetches, ["slow"]);
    for event in [page_ready("late edit"), page_ready("slow")] {
        let _ = state.apply_core_event(event);
    }
    assert_eq!(staged(&state), ["draft", "slow"]);
    assert!(state.pending_url_fetches.is_empty());
}

#[test]
fn images_over_the_request_limit_are_refused_with_one_notification() {
    let mut state = ShaleUiState {
        active_provider: ProviderKind::OpenRouter,
        ..ShaleUiState::default()
    };
    for index in 0..150 {
        let _ = state.apply_core_event(CoreEvent::ContextAttachmentReady {
            target: None,
            window_id: state.window_id,
            attachment: test_image(&format!("shot-{index}.png"), 30),
            source_url: None,
        });
    }
    assert_eq!(state.composer_attachments.len(), 100);
    assert_eq!(state.notifications.len(), 1);
    let message = &state.notifications[0].message;
    assert!(message.contains("`shot-100.png`"), "{message}");
    assert!(message.contains("47 more"), "{message}");
    assert!(message.contains("at most 100 images"), "{message}");
}

#[test]
fn composer_warns_when_images_push_older_ones_out_of_the_request() {
    let conversation = Conversation::new("Images");
    let mut earlier = Message::user(conversation.id, None, "Look");
    earlier.attachments = vec![test_image("old.png", 3_000_000); 4];
    let earlier_id = earlier.id;
    let mut tree = ConversationTree::new(conversation);
    tree.insert_message(earlier).expect("message");
    let mut state = ShaleUiState {
        active_provider: ProviderKind::Google,
        active_tree: Some(tree),
        ..ShaleUiState::default()
    };
    state.rebuild_active_path_cache();
    assert_eq!(state.composer_image_total(), None);

    // A message without images also sends the earlier ones again.
    state.active_provider = ProviderKind::OpenRouter;
    let tree = state.active_tree.as_mut().expect("tree");
    let mut many = Message::user(tree.conversation().id, Some(earlier_id), "More");
    many.attachments = vec![test_image("small.png", 30); 100];
    let many_id = tree.insert_message(many).expect("message");
    state.rebuild_active_path_cache();
    let total = state.composer_image_total().expect("a warning");
    assert_eq!((total.count, total.is_over_limit), (0, true));
    // An Arena session stays set after the user goes back to the chat.
    let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    state.arena_session = Some(ArenaSession::new("Compare", vec![column]).expect("session"));
    assert_eq!(state.composer_image_total(), Some(total));
    state.active_provider = ProviderKind::OpenAi;
    assert_eq!(state.composer_image_total(), None);
    // Only the images before an edited message are sent with it.
    state.active_provider = ProviderKind::OpenRouter;
    state.editing_message_id = Some(many_id);
    assert_eq!(state.composer_image_total(), None);

    state.active_provider = ProviderKind::Google;
    assert!(state.attach_to_composer(test_image("new.png", 3_000_000)));
    let total = state.composer_image_total().expect("an image");
    assert_eq!((total.count, total.size_bytes), (1, 3_000_000));
    assert!(
        total.is_over_limit,
        "20 MB of base64 with the earlier images"
    );

    // An edit replaces the earlier message, so its images are not sent next to the new ones.
    state.editing_message_id = Some(earlier_id);
    assert!(
        !state
            .composer_image_total()
            .expect("an image")
            .is_over_limit
    );

    state.editing_message_id = None;
    state.active_provider = ProviderKind::OpenAi;
    assert!(
        !state
            .composer_image_total()
            .expect("an image")
            .is_over_limit
    );
}

#[test]
fn url_fetch_results_apply_only_to_the_requesting_window() {
    let url = "https://example.com/docs".to_owned();
    let mut requester = ShaleUiState::default();
    let mut other = ShaleUiState::default();
    assert_ne!(requester.window_id, other.window_id);
    // Both windows wait for the same URL, so matching on the URL alone is not enough.
    requester.pending_url_fetches.push(url.clone());
    other.pending_url_fetches.push(url.clone());

    let failed = CoreEvent::ContextAttachmentFailed {
        window_id: requester.window_id,
        label: url.clone(),
        error: "blocked address".into(),
        source_url: Some(url.clone()),
    };
    let _ = requester.apply_core_event(failed.clone());
    let _ = other.apply_core_event(failed);
    assert!(requester.pending_url_fetches.is_empty());
    assert_eq!(requester.notifications.len(), 1);
    assert_eq!(requester.notifications[0].title, "URL Context Error");
    assert_eq!(requester.notifications[0].message, "blocked address");
    assert_eq!(other.pending_url_fetches, vec![url.clone()]);
    assert!(other.notifications.is_empty());

    requester.pending_url_fetches.push(url.clone());
    let ready = CoreEvent::ContextAttachmentReady {
        target: None,
        window_id: requester.window_id,
        attachment: Attachment {
            id: AttachmentId::new(),
            name: "docs".into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::TextSnippet,
            size_bytes: 4,
            path: Some(url.clone()),
            data_base64: Some("ZG9jcw==".into()),
            blob_sha256: None,
        },
        source_url: Some(url.clone()),
    };
    let _ = requester.apply_core_event(ready.clone());
    let _ = other.apply_core_event(ready);
    assert!(requester.pending_url_fetches.is_empty());
    assert_eq!(requester.composer_attachments.len(), 1);
    assert_eq!(other.pending_url_fetches, vec![url]);
    assert!(other.composer_attachments.is_empty());
}
