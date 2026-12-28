//! Tests of several windows: new chats and searches reach only the window that asked.

use std::collections::HashMap;

use chrono::Utc;
use shale_core::{
    AppCommand, AppPreferences, Conversation, ConversationId, ConversationSummary,
    ConversationTree, CoreEvent, DEFAULT_MODEL_ID, DEFAULT_OPENAI_MODEL_ID, Message, MessageId,
    MessageStatus, ModelParams, ProviderKind, Role, SearchHit,
};

use super::super::ShaleUiState;
use super::super::types::{PendingSend, next_create_conversation_request_id};

use super::test_text_attachment;

#[test]
fn multi_window_blank_window_does_not_hijack_and_preserves_local_layout() {
    let conv_a = Conversation::new("Window 1 Thread");
    let conv_a_id = conv_a.id;
    let tree_a = ConversationTree::new(conv_a);

    let conv_b = Conversation::new("Window 2 Thread");
    let conv_b_id = conv_b.id;
    let tree_b = ConversationTree::new(conv_b);

    // Blank secondary window: multi_window_scoped = true, accept_initial_conversation = false.
    let mut blank_secondary = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: false,
        ..ShaleUiState::default()
    };

    // Clicking a conversation in Window 1 emits ConversationLoaded(tree_a);
    // blank Window 2 must NOT hijack it.
    blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a.clone()),
    });
    assert!(
        blank_secondary.active_tree.is_none(),
        "blank secondary window must not hijack ConversationLoaded from another window"
    );

    // Explicit request from Window 2 succeeds.
    blank_secondary.pending_conversation_id = Some(conv_b_id);
    blank_secondary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert_eq!(blank_secondary.active_conversation_id(), Some(conv_b_id));

    // Primary window accepts the initial bootstrap ConversationLoaded once, then ignores
    // unrequested ConversationLoaded broadcasts from other windows.
    let mut primary = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: true,
        ..ShaleUiState::default()
    };
    primary.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    assert_eq!(primary.active_conversation_id(), Some(conv_a_id));
    assert!(!primary.accept_initial_conversation);

    // Initial PreferencesLoaded hydrates layout; subsequent broadcast from another window's
    // SyncWindowState must preserve local sidebar/inspector collapse state.
    let initial_prefs = AppPreferences {
        sidebar_collapsed: false,
        inspector_collapsed: false,
        ..Default::default()
    };
    primary.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: initial_prefs,
    });
    assert!(!primary.sidebar_collapsed);
    assert!(!primary.inspector_collapsed);

    // User collapses sidebar and inspector locally in Window 1.
    primary.sidebar_collapsed = true;
    primary.inspector_collapsed = true;

    let broadcast_prefs = AppPreferences {
        sidebar_collapsed: false,
        inspector_collapsed: false,
        always_visible_focus_rings: true,
        ..Default::default()
    };
    primary.apply_core_event(CoreEvent::PreferencesLoaded {
        preferences: broadcast_prefs,
    });
    assert!(
        primary.sidebar_collapsed,
        "PreferencesLoaded broadcast must not clobber local sidebar_collapsed"
    );
    assert!(
        primary.inspector_collapsed,
        "PreferencesLoaded broadcast must not clobber local inspector_collapsed"
    );
    assert!(
        primary.always_visible_focus_rings,
        "global accessibility preferences must still sync"
    );
}

#[test]
fn multi_window_promote_loads_in_initiating_window_without_hijacking_other_windows() {
    let win2_conv = Conversation::new("Window 2 Existing Chat");
    let win2_conv_id = win2_conv.id;
    let win2_tree = ConversationTree::new(win2_conv);

    let unrelated_conv = Conversation::new("Unrelated Other Window Click");
    let unrelated_tree = ConversationTree::new(unrelated_conv);

    // Window 1 starts blank after empty-store bootstrap (`accept_initial_conversation = false`).
    let mut win1 = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: false,
        ..ShaleUiState::default()
    };
    // Window 2 already displays its own active conversation.
    let mut win2 = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: false,
        active_tree: Some(win2_tree),
        ..ShaleUiState::default()
    };

    // 1. Arena "Continue in chat" from blank Window 1 pre-allocates `arena_id`.
    let arena_id = ConversationId::new();
    win1.pending_conversation_id = Some(arena_id);

    // An unrelated ConversationLoaded arriving before `arena_id` must be ignored
    // and must NOT clear `pending_conversation_id`.
    win1.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(unrelated_tree.clone()),
    });
    win2.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(unrelated_tree),
    });
    assert!(win1.active_tree.is_none());
    assert_eq!(win1.pending_conversation_id, Some(arena_id));
    assert_eq!(win2.active_conversation_id(), Some(win2_conv_id));

    let mut arena_conv = Conversation::new("Compare four models");
    arena_conv.id = arena_id;
    let mut arena_tree = ConversationTree::new(arena_conv);
    let u1 = arena_tree
        .insert_message(Message::user(arena_id, None, "Compare four models"))
        .unwrap();
    arena_tree
        .insert_message(Message::assistant(
            arena_id,
            Some(u1),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "Winning arena answer.",
            MessageStatus::Complete,
        ))
        .unwrap();
    let arena_summary = ConversationSummary {
        id: arena_id,
        title: "Compare four models".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: arena_tree.conversation().created_at,
        updated_at: arena_tree.conversation().updated_at,
        message_count: 2,
        preview: Some("Winning arena answer.".into()),
    };

    let eff1 = win1.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(arena_tree.clone()),
    });
    win1.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: arena_summary.clone(),
    });
    win2.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(arena_tree),
    });
    win2.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: arena_summary,
    });

    assert_eq!(win1.active_conversation_id(), Some(arena_id));
    assert_eq!(win1.pending_conversation_id, None);
    assert_eq!(win1.active_message_count(), 2);
    assert_eq!(eff1.reset_scroller, Some(2));
    assert!(eff1.scroll_to_end);
    assert!(win1.conversations.iter().any(|c| c.id == arena_id));
    assert_eq!(
        win2.active_conversation_id(),
        Some(win2_conv_id),
        "second window must retain its own conversation on broadcast promotion"
    );
    assert!(win2.conversations.iter().any(|c| c.id == arena_id));

    // 2. Quick Ask "Open in full chat" from non-blank Window 1 replaces the old conversation.
    let qa_id = ConversationId::new();
    win1.pending_conversation_id = Some(qa_id);
    let mut qa_conv = Conversation::new("Explain WAL checkpoints");
    qa_conv.id = qa_id;
    let mut qa_tree = ConversationTree::new(qa_conv);
    let u2 = qa_tree
        .insert_message(Message::user(qa_id, None, "Explain WAL checkpoints"))
        .unwrap();
    qa_tree
        .insert_message(Message::assistant(
            qa_id,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Checkpoints copy frames back to the main DB.",
            MessageStatus::Complete,
        ))
        .unwrap();
    let qa_summary = ConversationSummary {
        id: qa_id,
        title: "Explain WAL checkpoints".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: qa_tree.conversation().created_at,
        updated_at: qa_tree.conversation().updated_at,
        message_count: 2,
        preview: Some("Checkpoints copy frames back to the main DB.".into()),
    };

    let eff2 = win1.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(qa_tree.clone()),
    });
    win1.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: qa_summary.clone(),
    });
    win2.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(qa_tree),
    });
    win2.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: qa_summary,
    });

    assert_eq!(win1.active_conversation_id(), Some(qa_id));
    assert_eq!(win1.pending_conversation_id, None);
    assert_eq!(eff2.reset_scroller, Some(2));
    assert!(eff2.scroll_to_end);
    assert_eq!(
        win1.active_tree.as_ref().unwrap().current_active_path()[1].content,
        "Checkpoints copy frames back to the main DB."
    );
    assert_eq!(
        win2.active_conversation_id(),
        Some(win2_conv_id),
        "second window must still retain its own conversation after second promotion"
    );
}

#[test]
fn multi_window_concurrent_creates_correlate_pending_send_in_both_arrival_orders() {
    for deliver_b_first in [false, true] {
        let req_a = next_create_conversation_request_id();
        let req_b = next_create_conversation_request_id();
        assert_ne!(req_a, req_b);

        let att_a = test_text_attachment("notes_a.txt", "alpha context");
        let att_b = test_text_attachment("notes_b.txt", "beta context");

        let mut win_a = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            pending_create_request_id: Some(req_a),
            pending_sends: vec![PendingSend {
                request_id: req_a,
                content: "First message for Window A".into(),
                attachments: vec![att_a],
                provider_id: None,
                provider: ProviderKind::Anthropic,
                model_id: DEFAULT_MODEL_ID.into(),
                params: ModelParams::default(),
                use_knowledge: false,
                knowledge_overrides: HashMap::new(),
            }],
            ..ShaleUiState::default()
        };
        let mut win_b = ShaleUiState {
            multi_window_scoped: true,
            accept_initial_conversation: false,
            pending_create_request_id: Some(req_b),
            pending_sends: vec![PendingSend {
                request_id: req_b,
                content: "First message for Window B".into(),
                attachments: vec![att_b],
                provider_id: None,
                provider: ProviderKind::OpenAi,
                model_id: DEFAULT_OPENAI_MODEL_ID.into(),
                params: ModelParams::default(),
                use_knowledge: true,
                knowledge_overrides: HashMap::new(),
            }],
            ..ShaleUiState::default()
        };

        let conv_a = Conversation::new("Window A Thread");
        let conv_a_id = conv_a.id;
        let tree_a = ConversationTree::new(conv_a);

        let conv_b = Conversation::new("Window B Thread");
        let conv_b_id = conv_b.id;
        let tree_b = ConversationTree::new(conv_b);

        // An unrelated ConversationLoaded arriving while both creates are in flight
        // must never hijack either window or flush either pending send.
        let unrelated_conv = Conversation::new("Unrelated Thread");
        let unrelated_msg = Message::user(unrelated_conv.id, None, "existing");
        let unrelated_tree = ConversationTree::from_messages(unrelated_conv, vec![unrelated_msg])
            .expect("unrelated tree");
        let eff_u_a = win_a.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(unrelated_tree.clone()),
        });
        let eff_u_b = win_b.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(unrelated_tree),
        });
        assert!(eff_u_a.persist_knowledge_overrides.is_none());
        assert!(eff_u_b.persist_knowledge_overrides.is_none());
        assert_eq!(win_a.pending_sends.len(), 1);
        assert_eq!(win_b.pending_sends.len(), 1);
        assert!(win_a.active_tree.is_none());
        assert!(win_b.active_tree.is_none());

        let ev_a = CoreEvent::ConversationCreated {
            request_id: Some(req_a),
            tree: Box::new(tree_a),
        };
        let ev_b = CoreEvent::ConversationCreated {
            request_id: Some(req_b),
            tree: Box::new(tree_b),
        };

        let events = if deliver_b_first {
            vec![ev_b, ev_a]
        } else {
            vec![ev_a, ev_b]
        };

        // The engine has both messages already, so the windows only drop their copies.
        for ev in events {
            win_a.apply_core_event(ev.clone());
            win_b.apply_core_event(ev);
        }

        assert_eq!(win_a.active_conversation_id(), Some(conv_a_id));
        assert!(win_a.pending_sends.is_empty());
        assert!(win_a.pending_create_request_id.is_none());

        assert_eq!(win_b.active_conversation_id(), Some(conv_b_id));
        assert!(win_b.pending_sends.is_empty());
        assert!(win_b.pending_create_request_id.is_none());
    }
}

#[test]
fn failed_create_restores_draft_and_unrelated_load_or_create_never_dispatches() {
    let req_fail = next_create_conversation_request_id();
    let req_other = next_create_conversation_request_id();
    let att_1 = test_text_attachment("spec.md", "design spec");
    let att_2 = test_text_attachment("trace.log", "stack trace");

    let mut win = ShaleUiState {
        multi_window_scoped: true,
        accept_initial_conversation: false,
        pending_create_request_id: Some(req_fail),
        pending_sends: vec![PendingSend {
            request_id: req_fail,
            content: "Draft that failed to persist".into(),
            attachments: vec![att_1.clone(), att_2.clone()],
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: DEFAULT_MODEL_ID.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: HashMap::new(),
        }],
        ..ShaleUiState::default()
    };

    // Failure for a different window's request must not touch this window's queued send.
    let eff_other_fail = win.apply_core_event(CoreEvent::ConversationCreateFailed {
        request_id: Some(req_other),
        error: "other window error".into(),
    });
    assert!(eff_other_fail.restore_failed_send.is_none());
    assert!(!win.pending_sends.is_empty());
    assert!(win.composer_attachments.is_empty());

    // Matching creation failure offers the draft text + attachments back and clears pending state.
    let eff_fail = win.apply_core_event(CoreEvent::ConversationCreateFailed {
        request_id: Some(req_fail),
        error: "SQLite constraint failed".into(),
    });
    assert_eq!(eff_fail.restore_failed_send, Some(req_fail));
    assert_eq!(win.failed_sends.len(), 1);
    assert_eq!(win.failed_sends[0].content, "Draft that failed to persist");
    assert_eq!(
        win.failed_sends[0].attachments,
        vec![att_1.clone(), att_2.clone()]
    );
    assert!(win.pending_sends.is_empty());
    assert!(win.pending_create_request_id.is_none());
    assert!(win.notifications.iter().any(|n| n.title == "Create Failed"));

    // Subsequent unrelated ConversationLoaded (even when explicitly opened) and
    // unrelated ConversationCreated must never take the kept message.
    let existing_conv = Conversation::new("Existing Thread");
    let existing_id = existing_conv.id;
    let existing_msg = Message::user(existing_id, None, "prior turn");
    let existing_tree =
        ConversationTree::from_messages(existing_conv, vec![existing_msg]).expect("existing");
    win.pending_conversation_id = Some(existing_id);
    win.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(existing_tree),
    });
    assert_eq!(win.active_conversation_id(), Some(existing_id));

    let other_tree = ConversationTree::new(Conversation::new("Other Window Chat"));
    win.apply_core_event(CoreEvent::ConversationCreated {
        request_id: Some(req_other),
        tree: Box::new(other_tree),
    });
    assert_eq!(win.active_conversation_id(), Some(existing_id));
    assert!(win.composer_attachments.is_empty());
    assert_eq!(win.failed_sends[0].attachments, vec![att_1, att_2]);
}

#[test]
fn search_failure_is_reported_only_for_the_latest_search_of_its_window() {
    let mut searching = ShaleUiState::default();
    let mut other = ShaleUiState::default();
    let _ = searching.begin_global_search("alpha".into(), 50);
    let _ = searching.begin_global_search("alpha2".into(), 50);
    let failure = |request_seq| CoreEvent::SearchFailed {
        window_id: searching.window_id,
        request_seq,
        group_seq: None,
        message: "disk I/O error".into(),
    };
    let (stale, latest) = (failure(1), failure(2));

    other.apply_core_event(latest.clone());
    assert!(other.notifications.is_empty());
    searching.apply_core_event(stale);
    assert!(searching.notifications.is_empty());
    searching.apply_core_event(latest);
    assert_eq!(searching.notifications.len(), 1);
    assert_eq!(searching.notifications[0].title, "Search Failed");
}

#[test]
fn global_search_interleaved_windows_and_out_of_order_delivery() {
    let make_hit = |title: &str, snippet: &str| SearchHit {
        conversation_id: ConversationId::new(),
        conversation_title: title.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: snippet.to_owned(),
        role: Role::User,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };

    let hit_a1 = make_hit("Alpha Thread 1", "alpha first");
    let hit_b1 = make_hit("Beta Thread 1", "beta match");
    let hit_a2 = make_hit("Alpha Thread 2", "alpha second");

    // Delivery order #1: A2 arrives before A1, with B1 in between (A2 -> B1 -> A1).
    let mut win_a = ShaleUiState::default();
    let mut win_b = ShaleUiState::default();
    assert_ne!(win_a.window_id, win_b.window_id);

    let cmd_a1 = win_a.begin_global_search("alpha".into(), 50);
    let cmd_b1 = win_b.begin_global_search("beta".into(), 50);
    let cmd_a2 = win_a.begin_global_search("alpha2".into(), 50);

    let (a_id, a1_seq) = match cmd_a1 {
        AppCommand::SearchConversations {
            window_id,
            request_seq,
            query,
            ..
        } => {
            assert_eq!(query, "alpha");
            (window_id, request_seq)
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    };
    let (b_id, b1_seq) = match cmd_b1 {
        AppCommand::SearchConversations {
            window_id,
            request_seq,
            query,
            ..
        } => {
            assert_eq!(query, "beta");
            (window_id, request_seq)
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    };
    let (a2_id, a2_seq) = match cmd_a2 {
        AppCommand::SearchConversations {
            window_id,
            request_seq,
            query,
            ..
        } => {
            assert_eq!(query, "alpha2");
            (window_id, request_seq)
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    };
    assert_eq!(a_id, win_a.window_id);
    assert_eq!(a2_id, win_a.window_id);
    assert_eq!(b_id, win_b.window_id);
    assert_eq!(a1_seq, 1);
    assert_eq!(b1_seq, 1);
    assert_eq!(a2_seq, 2);

    let ev_a1 = CoreEvent::SearchResults {
        window_id: a_id,
        request_seq: a1_seq,
        query: "alpha".into(),
        hits: vec![hit_a1.clone()],
        elapsed_ms: 5,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_b1 = CoreEvent::SearchResults {
        window_id: b_id,
        request_seq: b1_seq,
        query: "beta".into(),
        hits: vec![hit_b1.clone()],
        elapsed_ms: 7,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_a2 = CoreEvent::SearchResults {
        window_id: a_id,
        request_seq: a2_seq,
        query: "alpha2".into(),
        hits: vec![hit_a2.clone()],
        elapsed_ms: 12,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };

    // Broadcast A2 -> B1 -> A1 to BOTH windows.
    for ev in [&ev_a2, &ev_b1, &ev_a1] {
        win_a.apply_core_event(ev.clone());
        win_b.apply_core_event(ev.clone());
    }

    assert_eq!(win_a.search_query, "alpha2");
    assert_eq!(win_a.search_hits, vec![hit_a2.clone()]);
    assert_eq!(win_a.search_elapsed_ms, 12);
    assert_eq!(win_a.last_applied_search_seq, 2);

    assert_eq!(win_b.search_query, "beta");
    assert_eq!(win_b.search_hits, vec![hit_b1.clone()]);
    assert_eq!(win_b.search_elapsed_ms, 7);
    assert_eq!(win_b.last_applied_search_seq, 1);

    // Delivery order #2: stale A1 arrives FIRST (before A2), then B1, then A2.
    // Neither window may ever accept A1 even before A2 arrives.
    let mut win_a = ShaleUiState::default();
    let mut win_b = ShaleUiState::default();
    let _ = win_a.begin_global_search("alpha".into(), 50);
    let _ = win_b.begin_global_search("beta".into(), 50);
    let _ = win_a.begin_global_search("alpha2".into(), 50);

    let ev_a1 = CoreEvent::SearchResults {
        window_id: win_a.window_id,
        request_seq: 1,
        query: "alpha".into(),
        hits: vec![hit_a1],
        elapsed_ms: 5,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_b1 = CoreEvent::SearchResults {
        window_id: win_b.window_id,
        request_seq: 1,
        query: "beta".into(),
        hits: vec![hit_b1.clone()],
        elapsed_ms: 7,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_a2 = CoreEvent::SearchResults {
        window_id: win_a.window_id,
        request_seq: 2,
        query: "alpha2".into(),
        hits: vec![hit_a2.clone()],
        elapsed_ms: 12,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };

    // Deliver stale A1 first: both windows must ignore it.
    win_a.apply_core_event(ev_a1.clone());
    win_b.apply_core_event(ev_a1);
    assert_eq!(win_a.search_query, "alpha2");
    assert!(
        win_a.search_hits.is_empty(),
        "Window A must reject stale A1"
    );
    assert_eq!(win_b.search_query, "beta");
    assert!(
        win_b.search_hits.is_empty(),
        "Window B must reject Window A's A1"
    );

    // Deliver B1 next: only Window B accepts it.
    win_a.apply_core_event(ev_b1.clone());
    win_b.apply_core_event(ev_b1);
    assert_eq!(win_a.search_query, "alpha2");
    assert!(
        win_a.search_hits.is_empty(),
        "Window A must reject Window B's B1"
    );
    assert_eq!(win_b.search_query, "beta");
    assert_eq!(win_b.search_hits, vec![hit_b1.clone()]);

    // Deliver A2 last: only Window A accepts it.
    win_a.apply_core_event(ev_a2.clone());
    win_b.apply_core_event(ev_a2);
    assert_eq!(win_a.search_query, "alpha2");
    assert_eq!(win_a.search_hits, vec![hit_a2]);
    assert_eq!(win_b.search_query, "beta");
    assert_eq!(win_b.search_hits, vec![hit_b1]);
}

#[test]
fn deleted_text_leaves_global_search_in_every_window() {
    let conversation_id = ConversationId::new();
    let hit = |conversation_id, snippet: &str| SearchHit {
        conversation_id,
        conversation_title: snippet.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: snippet.to_owned(),
        role: Role::User,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };
    let other = hit(ConversationId::new(), "another key");
    let answer = |state: &ShaleUiState, hits: Vec<SearchHit>| CoreEvent::SearchResults {
        window_id: state.window_id,
        request_seq: state.search_request_seq,
        query: "key".into(),
        hits,
        elapsed_ms: 1,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    // Neither the window's own chat nor its loaded tree matters.
    let message_id = MessageId::new();
    for event in [
        CoreEvent::MessageDeleted {
            conversation_id,
            message_id,
            active_leaf: None,
        },
        CoreEvent::ConversationDeleted { conversation_id },
    ] {
        let mut state = ShaleUiState::default();
        assert!(!state.apply_core_event(event.clone()).repeat_global_search);

        let _ = state.begin_global_search("key".into(), 50);
        // The answer on its way can still hold the deleted text, so it is replaced.
        let late = answer(&state, vec![hit(conversation_id, "sk-zebra key")]);
        assert!(state.apply_core_event(event.clone()).repeat_global_search);
        let _ = state.repeat_global_search(50);
        state.apply_core_event(late);
        assert!(state.search_hits.is_empty());

        let shown = vec![hit(conversation_id, "sk-zebra key"), other.clone()];
        let shown = answer(&state, shown);
        state.apply_core_event(shown);
        state.global_search_selected = 1;
        assert!(state.apply_core_event(event.clone()).repeat_global_search);
        assert_eq!(state.search_hits, std::slice::from_ref(&other));
        assert_eq!(state.global_search_selected, 0);

        // Nothing of this conversation is shown any more.
        assert!(!state.apply_core_event(event).repeat_global_search);

        // A window that missed events cannot know what is gone.
        assert!(state.forget_after_missed_events());
        assert!(state.search_hits.is_empty());
    }
}

#[test]
fn global_search_forwards_filters_and_honors_hit_has_code() {
    let mut state = ShaleUiState {
        global_search_role_filter: Some(Role::User),
        global_search_has_code_only: true,
        global_search_sort: shale_core::SearchSort::Newest,
        global_search_group_by_conversation: true,
        ..ShaleUiState::default()
    };

    match state.begin_global_search("tokio".into(), 50) {
        AppCommand::SearchConversations {
            query,
            limit,
            role,
            has_code,
            sort,
            group_by_conversation,
            offset,
            ..
        } => {
            assert_eq!(query, "tokio");
            assert_eq!(limit, 50);
            assert_eq!(role, Some(Role::User));
            assert!(has_code);
            assert_eq!(sort, shale_core::SearchSort::Newest);
            assert!(group_by_conversation);
            assert_eq!(offset, 0);
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    }

    match state.repeat_global_search(50) {
        AppCommand::SearchConversations {
            query,
            role,
            has_code,
            sort,
            group_by_conversation,
            offset,
            ..
        } => {
            assert_eq!(query, "tokio");
            assert_eq!(role, Some(Role::User));
            assert!(has_code);
            assert_eq!(sort, shale_core::SearchSort::Newest);
            assert!(group_by_conversation);
            assert_eq!(offset, 0);
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    }

    // A hit from another conversation (not in active_tree) whose 18-token snippet
    // has no backticks must still pass Has Code filtering when `hit.has_code` is true.
    let distant_code_hit = SearchHit {
        conversation_id: ConversationId::new(),
        conversation_title: "Other Chat".into(),
        message_id: Some(MessageId::new()),
        snippet: "tokio runtime explanation with prose only…".into(),
        role: Role::User,
        created_at: Utc::now(),
        has_code: true,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };
    let plain_hit = SearchHit {
        has_code: false,
        message_id: Some(MessageId::new()),
        ..distant_code_hit.clone()
    };
    state.active_tree = None;
    state.search_hits = vec![distant_code_hit.clone(), plain_hit];

    assert_eq!(state.filtered_search_hits(), vec![distant_code_hit]);
}

#[test]
fn title_hits_are_excluded_by_role_and_code_filters_and_deleted_cleanly() {
    let title_conv = ConversationId::new();
    let title_hit = SearchHit {
        conversation_id: title_conv,
        conversation_title: "Fix `tokio` panic".into(),
        message_id: None,
        snippet: "Fix `\u{E000}tokio\u{E001}` panic".into(),
        role: Role::System,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Title,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };
    let mut state = ShaleUiState {
        search_query: "tokio".into(),
        search_hits: vec![title_hit.clone()],
        ..ShaleUiState::default()
    };
    assert_eq!(state.filtered_search_hits(), vec![title_hit]);
    assert!(!crate::state::search_hit_has_code(
        &state.search_hits[0],
        None
    ));

    state.global_search_role_filter = Some(Role::System);
    assert!(state.filtered_search_hits().is_empty());

    state.global_search_role_filter = None;
    state.global_search_has_code_only = true;
    assert!(state.filtered_search_hits().is_empty());

    assert!(
        state
            .apply_core_event(CoreEvent::ConversationDeleted {
                conversation_id: title_conv,
            })
            .repeat_global_search
    );
    assert!(state.search_hits.is_empty());
}

#[test]
fn global_search_paging_appends_dedups_and_guards_stale_pages_and_groups() {
    let mut state = ShaleUiState {
        global_search_group_by_conversation: true,
        ..ShaleUiState::default()
    };
    let conv_a = ConversationId::new();
    let hit = |conversation_id, label: &str| SearchHit {
        conversation_id,
        conversation_title: label.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: label.to_owned(),
        role: Role::User,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 2,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };
    let first = hit(conv_a, "lead");
    let second = hit(ConversationId::new(), "page-two");
    let extra = hit(conv_a, "extra-in-chat");

    let _ = state.begin_global_search("python".into(), 1);
    let page1_seq = state.search_request_seq;
    let group_seq_1 = state.search_group_seq;
    state.apply_core_event(CoreEvent::SearchResults {
        window_id: state.window_id,
        request_seq: page1_seq,
        query: "python".into(),
        hits: vec![first.clone()],
        elapsed_ms: 4,
        offset: 0,
        has_more: true,
        query_truncated: true,
    });
    assert!(state.search_has_more);
    assert!(state.search_query_truncated);
    assert_eq!(state.search_next_offset, 1);

    // Expanding a group sends SearchConversationHits with the active group_seq.
    let expand_cmd = state
        .toggle_search_group(conv_a, 50)
        .expect("expand command");
    assert!(matches!(
        expand_cmd,
        AppCommand::SearchConversationHits {
            conversation_id,
            group_seq,
            offset: 0,
            ..
        } if conversation_id == conv_a && group_seq == group_seq_1
    ));

    // Clicking Load more bumps request_seq without invalidating group_seq.
    let more_cmd = state.load_more_global_search(1).expect("load more");
    let page2_seq = match more_cmd {
        AppCommand::SearchConversations {
            request_seq,
            offset,
            group_by_conversation,
            ..
        } => {
            assert_eq!(offset, 1);
            assert!(group_by_conversation);
            request_seq
        }
        other => panic!("unexpected command: {other:?}"),
    };
    assert!(state.search_loading_more);

    // A stale SearchResults event from page 1 must be ignored while page 2 is in flight.
    state.apply_core_event(CoreEvent::SearchResults {
        window_id: state.window_id,
        request_seq: page1_seq,
        query: "python".into(),
        hits: Vec::new(),
        elapsed_ms: 1,
        offset: 0,
        has_more: false,
        query_truncated: false,
    });
    assert!(state.search_loading_more);
    assert_eq!(state.search_hits.len(), 1);

    // Group failure carrying the original request_seq still clears group loading after Load more.
    state.apply_core_event(CoreEvent::SearchFailed {
        window_id: state.window_id,
        request_seq: page1_seq,
        group_seq: Some(group_seq_1),
        message: "evicted".into(),
    });
    assert!(state.search_loading_more);
    assert!(!state.expanded_search_groups[&conv_a].loading);

    // Group hits for the unchanged group_seq still apply while paging.
    state.apply_core_event(CoreEvent::SearchConversationHits {
        window_id: state.window_id,
        request_seq: page1_seq,
        group_seq: group_seq_1,
        conversation_id: conv_a,
        hits: vec![first.clone(), extra.clone()],
        offset: 0,
        has_more: false,
    });
    assert_eq!(
        state.displayed_search_hits(),
        vec![first.clone(), extra.clone()]
    );

    // Collapsing clamps global_search_selected to the remaining rows.
    state.global_search_selected = 1;
    assert!(state.toggle_search_group(conv_a, 50).is_none());
    assert_eq!(state.global_search_selected, 0);

    // Page 2 arrives with a duplicate of `first` plus `second`: deduped and next_offset tracks raw count.
    state.apply_core_event(CoreEvent::SearchResults {
        window_id: state.window_id,
        request_seq: page2_seq,
        query: "python".into(),
        hits: vec![first.clone(), second.clone()],
        elapsed_ms: 6,
        offset: 1,
        has_more: false,
        query_truncated: true,
    });
    assert!(!state.search_has_more);
    assert!(!state.search_loading_more);
    assert_eq!(state.search_next_offset, 3);
    assert_eq!(state.search_hits, vec![first, second]);

    // Starting a new search clears expanded groups and ignores stale group results.
    let _ = state.begin_global_search("rust".into(), 50);
    assert!(state.expanded_search_groups.is_empty());
    assert!(state.search_group_seq > group_seq_1);
    state.apply_core_event(CoreEvent::SearchConversationHits {
        window_id: state.window_id,
        request_seq: page2_seq,
        group_seq: group_seq_1,
        conversation_id: conv_a,
        hits: vec![extra],
        offset: 0,
        has_more: false,
    });
    assert!(state.expanded_search_groups.is_empty());
}

#[test]
fn global_search_forwards_archived_tag_folder_and_filters_hits_recursively() {
    use shale_core::{Folder, SearchArchivedScope};

    let f0 = Folder::new("Work", 0);
    let f0_id = f0.id;
    let mut f1 = Folder::new("Backend", 0);
    f1.parent_id = Some(f0_id);
    let mut f2 = Folder::new("SQLite", 0);
    f2.parent_id = Some(f1.id);
    let mut f3 = Folder::new("FTS5", 0);
    f3.parent_id = Some(f2.id);
    let f3_id = f3.id;
    let other = Folder::new("Personal", 1);
    let other_id = other.id;

    let make_hit = |title: &str, archived: bool, folder_id, tags: &[&str]| SearchHit {
        conversation_id: ConversationId::new(),
        conversation_title: title.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: format!("{title} snippet"),
        role: Role::Assistant,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived,
        folder_id,
        tags: tags.iter().map(|s| (*s).to_owned()).collect(),
    };

    let deep_active = make_hit("Deep Active", false, Some(f3_id), &["rust", "perf"]);
    let deep_archived = make_hit("Deep Archived", true, Some(f3_id), &["rust", "legacy"]);
    let sibling_hit = make_hit("Sibling", false, Some(other_id), &["rust"]);

    let mut state = ShaleUiState {
        folders: vec![f0, f1, f2, f3, other.clone()],
        search_hits: vec![deep_active.clone(), deep_archived.clone(), sibling_hit],
        global_search_archived: SearchArchivedScope::Include,
        global_search_tag_filter: Some("rust".into()),
        global_search_folder_filter: Some(f0_id),
        ..ShaleUiState::default()
    };

    // Command builders forward archived, tag, and folder_id.
    match state.begin_global_search("fts".into(), 50) {
        AppCommand::SearchConversations {
            archived,
            tag,
            folder_id,
            ..
        } => {
            assert_eq!(archived, SearchArchivedScope::Include);
            assert_eq!(tag.as_deref(), Some("rust"));
            assert_eq!(folder_id, Some(f0_id));
        }
        other => panic!("expected SearchConversations, got {other:?}"),
    }

    // Folder subtree + Include + tag matches both active and archived hits at depth 4, excluding sibling.
    assert_eq!(
        state.filtered_search_hits(),
        vec![deep_active.clone(), deep_archived.clone()]
    );

    // Default Exclude hides archived hit; Only shows archived hit exclusively.
    state.global_search_archived = SearchArchivedScope::Exclude;
    assert_eq!(state.filtered_search_hits(), vec![deep_active]);
    assert_eq!(state.available_global_search_tags(), vec!["perf", "rust"]);

    state.global_search_archived = SearchArchivedScope::Only;
    assert_eq!(state.filtered_search_hits(), vec![deep_archived]);
    assert_eq!(state.available_global_search_tags(), vec!["legacy", "rust"]);

    // Folder display path formats the full depth-4 breadcrumb and handles orphan ancestors
    // consistently with `global_search_folder_options()`.
    assert_eq!(
        state.folder_display_path(f3_id).as_deref(),
        Some("Work / Backend / SQLite / FTS5")
    );
    let mut orphan = Folder::new("Orphan", 2);
    orphan.parent_id = Some(shale_core::FolderId::new());
    let orphan_id = orphan.id;
    state.folders.push(orphan);
    assert_eq!(
        state.folder_display_path(orphan_id).as_deref(),
        Some("Orphan")
    );
    assert_eq!(state.folder_display_path(shale_core::FolderId::new()), None);

    // Deleting the selected folder via ConversationsLoaded while a query is active clears
    // global_search_folder_filter AND triggers repeat_global_search.
    let deleted_effect = state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: Vec::new(),
        folders: vec![other],
    });
    assert_eq!(state.global_search_folder_filter, None);
    assert!(deleted_effect.repeat_global_search);

    // Deleting the selected folder when the search query is empty clears the filter without repeating.
    state.search_query = "   ".into();
    state.global_search_folder_filter = Some(other_id);
    let idle_effect = state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: Vec::new(),
        folders: Vec::new(),
    });
    assert_eq!(state.global_search_folder_filter, None);
    assert!(!idle_effect.repeat_global_search);
}

#[test]
fn global_search_syncs_hit_metadata_and_repeats_on_archive_folder_and_tag_mutations() {
    use crate::state::ExpandedSearchGroup;
    use shale_core::{Conversation, ConversationSummary, Folder, SearchArchivedScope};

    let work = Folder::new("Work", 0);
    let work_id = work.id;
    let personal = Folder::new("Personal", 1);
    let personal_id = personal.id;

    let mut conv = Conversation::new("Topaz Notes");
    conv.folder_id = Some(work_id);
    conv.tags = vec!["rust".into()];
    let conv_id = conv.id;

    let mut other_conv = Conversation::new("Topaz Backup");
    other_conv.folder_id = Some(work_id);
    other_conv.tags = vec!["rust".into()];
    let other_id = other_conv.id;

    let to_summary = |c: &Conversation| ConversationSummary {
        id: c.id,
        title: c.title.clone(),
        folder_id: c.folder_id,
        pinned: c.pinned,
        archived: c.archived,
        tags: c.tags.clone(),
        preset_id: c.preset_id,
        created_at: c.created_at,
        updated_at: c.updated_at,
        message_count: 2,
        preview: None,
    };

    let make_hit = |cid: ConversationId, title: &str, folder_id, tags: &[&str]| SearchHit {
        conversation_id: cid,
        conversation_title: title.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: format!("{title} topaz snippet"),
        role: Role::Assistant,
        created_at: Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 1,
        archived: false,
        folder_id,
        tags: tags.iter().map(|s| (*s).to_owned()).collect(),
    };

    let lead_hit = make_hit(conv_id, "Topaz Notes", Some(work_id), &["rust"]);
    let child_hit = make_hit(conv_id, "Topaz Notes", Some(work_id), &["rust"]);
    let other_hit = make_hit(other_id, "Topaz Backup", Some(work_id), &["rust"]);

    let mut state = ShaleUiState {
        conversations: vec![to_summary(&conv), to_summary(&other_conv)],
        conversations_loaded: true,
        folders: vec![work.clone(), personal.clone()],
        search_query: "topaz".into(),
        global_search_group_by_conversation: true,
        global_search_selected: 1,
        search_hits: vec![lead_hit, other_hit],
        ..ShaleUiState::default()
    };
    state.expanded_search_groups.insert(
        conv_id,
        ExpandedSearchGroup {
            hits: vec![child_hit],
            next_offset: 1,
            has_more: false,
            loading: false,
        },
    );

    // 1. Archiving via ConversationUpdated syncs both search_hits & expanded_search_groups,
    // immediately hides it under default Exclude, clamps selection, and repeats the search.
    let mut archived_conv = conv;
    archived_conv.archived = true;
    archived_conv.title = "Topaz Vault".into();
    let effect = state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: archived_conv.clone(),
    });
    assert!(effect.repeat_global_search);
    assert!(state.search_hits[0].archived);
    assert_eq!(state.search_hits[0].conversation_title, "Topaz Vault");
    assert!(state.expanded_search_groups[&conv_id].hits[0].archived);
    assert_eq!(
        state.expanded_search_groups[&conv_id].hits[0].conversation_title,
        "Topaz Vault"
    );
    assert_eq!(state.filtered_search_hits().len(), 1);
    assert_eq!(state.filtered_search_hits()[0].conversation_id, other_id);
    assert_eq!(state.displayed_search_hits().len(), 1);
    assert_eq!(state.global_search_selected, 0);

    // Follow-up ConversationSummaryUpdated carrying the same metadata does NOT re-trigger search.
    let dup_effect = state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: to_summary(&archived_conv),
    });
    assert!(!dup_effect.repeat_global_search);

    // 2. Normal non-filter ConversationUpdated (e.g. title or updated_at change during streaming)
    // updates title on cached hits without triggering repeat_global_search.
    let mut renamed = archived_conv;
    renamed.title = "Topaz Vault Renamed".into();
    renamed.updated_at = Utc::now() + chrono::Duration::seconds(5);
    let rename_effect = state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: renamed.clone(),
    });
    assert!(!rename_effect.repeat_global_search);
    assert_eq!(
        state.search_hits[0].conversation_title,
        "Topaz Vault Renamed"
    );
    assert_eq!(
        state.expanded_search_groups[&conv_id].hits[0].conversation_title,
        "Topaz Vault Renamed"
    );

    // 3. Updating folder_id and tags via ConversationSummaryUpdated syncs both search_hits and
    // expanded_search_groups and triggers repeat_global_search.
    let mut moved_tagged = renamed;
    moved_tagged.archived = false;
    moved_tagged.folder_id = Some(personal_id);
    moved_tagged.tags = vec!["sqlite".into()];
    let summary_effect = state.apply_core_event(CoreEvent::ConversationSummaryUpdated {
        summary: to_summary(&moved_tagged),
    });
    assert!(summary_effect.repeat_global_search);
    assert!(!state.search_hits[0].archived);
    assert_eq!(state.search_hits[0].folder_id, Some(personal_id));
    assert_eq!(state.search_hits[0].tags, vec!["sqlite"]);
    assert!(!state.expanded_search_groups[&conv_id].hits[0].archived);
    assert_eq!(
        state.expanded_search_groups[&conv_id].hits[0].folder_id,
        Some(personal_id)
    );
    assert_eq!(
        state.expanded_search_groups[&conv_id].hits[0].tags,
        vec!["sqlite"]
    );
    assert_eq!(state.filtered_search_hits().len(), 2);

    // 4. Bulk archive via ConversationsLoaded syncs cached hits and repeats the active search.
    let mut bulk_archived_other = other_conv;
    bulk_archived_other.archived = true;
    let bulk_effect = state.apply_core_event(CoreEvent::ConversationsLoaded {
        conversations: vec![to_summary(&moved_tagged), to_summary(&bulk_archived_other)],
        folders: vec![work, personal],
    });
    assert!(bulk_effect.repeat_global_search);
    assert!(state.search_hits[1].archived);
    assert_eq!(state.global_search_archived, SearchArchivedScope::Exclude);
    assert_eq!(state.filtered_search_hits().len(), 1);
    assert_eq!(state.filtered_search_hits()[0].conversation_id, conv_id);

    // 5. Unarchiving a conversation that is currently absent from search_hits still repeats search.
    state.search_hits.retain(|h| h.conversation_id != other_id);
    let mut unarchived_other = bulk_archived_other;
    unarchived_other.archived = false;
    let unarchive_effect = state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: unarchived_other,
    });
    assert!(unarchive_effect.repeat_global_search);

    // 6. With an empty query, metadata still syncs onto cached hits without repeating search.
    state.search_query.clear();
    let mut retagged = moved_tagged;
    retagged.tags = vec!["perf".into()];
    let empty_query_effect = state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: retagged,
    });
    assert!(!empty_query_effect.repeat_global_search);
    assert_eq!(state.search_hits[0].tags, vec!["perf"]);
    assert_eq!(
        state.expanded_search_groups[&conv_id].hits[0].tags,
        vec!["perf"]
    );
}
