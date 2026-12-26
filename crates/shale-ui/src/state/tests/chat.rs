//! Tests of the open conversation: branches, streaming, reloads and deleted messages.

use std::collections::HashSet;

use serde_json::json;
use shale_core::{
    Conversation, ConversationId, ConversationTree, CoreEvent, Message, MessageId, MessageStatus,
    ProviderKind, ToolCallId, ToolCallRecord, estimate_message_tokens,
};

use super::super::ShaleUiState;
use super::super::chat::ActivePathNode;
use super::super::find::InChatFindField;
use super::super::models::ModelPickerTarget;
use super::super::types::AppMode;

use super::knowledge::{build_rag_tree, test_core_citation};
use super::{streaming_state, window_state};

#[test]
fn first_pending_tool_call_and_active_gate_respect_branch_mode_and_overlays() {
    let mut state = ShaleUiState::default();
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.has_active_pending_approval());

    let conv = Conversation::new("Approval test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let root_user = Message::user(conv_id, None, "Run tools");
    let root_id = root_user.id;
    tree.insert_message(root_user).expect("insert root");

    let mut approved_tc = ToolCallRecord::pending("shell", "ls", json!({}));
    approved_tc.approval = shale_core::ToolApprovalState::Approved;
    let pending_tc1 = ToolCallRecord::pending("shell", "cat", json!({"path": "a.txt"}));
    let pending_tc1_id = pending_tc1.id;
    let pending_tc2 = ToolCallRecord::pending("shell", "cat", json!({"path": "b.txt"}));
    let mut branch_a = Message::assistant(
        conv_id,
        Some(root_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Branch A",
        MessageStatus::Streaming,
    );
    let branch_a_id = branch_a.id;
    branch_a.tool_calls = vec![approved_tc, pending_tc1, pending_tc2];
    tree.insert_message(branch_a).expect("insert branch A");

    // Second sibling branch with NO pending tool calls becomes active upon insert.
    let branch_b = Message::assistant(
        conv_id,
        Some(root_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Branch B",
        MessageStatus::Complete,
    );
    tree.insert_message(branch_b).expect("insert branch B");
    state.active_tree = Some(tree);

    // Inactive branch's pending calls must NOT be reported.
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.has_active_pending_approval());

    // Switch back to Branch A: first pending call (skipping approved) is reported.
    state
        .active_tree
        .as_mut()
        .expect("tree")
        .switch_to_branch(branch_a_id)
        .expect("switch to branch A");
    assert_eq!(
        state.first_pending_tool_call(),
        Some((conv_id, branch_a_id, pending_tc1_id))
    );
    assert!(state.has_active_pending_approval());

    // Non-Chat modes disable the active pending approval shortcut context.
    for mode in [AppMode::Arena, AppMode::Settings] {
        state.mode = mode;
        assert!(!state.has_active_pending_approval());
    }
    state.mode = AppMode::Chat;
    assert!(state.has_active_pending_approval());

    // Modal overlays and standalone/overlay Quick Ask also disable it.
    state.quick_ask_open = true;
    assert!(!state.has_active_pending_approval());
    state.quick_ask_open = false;

    state.model_picker_target = Some(ModelPickerTarget::ActiveChat);
    assert!(!state.has_active_pending_approval());
    state.model_picker_target = None;

    state.command_palette_open = true;
    assert!(!state.has_active_pending_approval());
    state.command_palette_open = false;

    state.global_search_open = true;
    assert!(!state.has_active_pending_approval());
    state.global_search_open = false;

    state.keyboard_cheatsheet_open = true;
    assert!(!state.has_active_pending_approval());
    state.keyboard_cheatsheet_open = false;

    state.standalone_quick_ask = true;
    assert!(!state.has_active_pending_approval());
    state.standalone_quick_ask = false;
    assert!(state.has_active_pending_approval());
}

#[test]
fn generating_branch_points_at_row_where_branches_split() {
    let conv = Conversation::new("Split");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let assistant = |parent, text: &str| {
        Message::assistant(
            conv_id,
            Some(parent),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            text,
            MessageStatus::Complete,
        )
    };
    let mut insert = |msg| tree.insert_message(msg).expect("insert");
    let prompt_id = insert(Message::user(conv_id, None, "Prompt"));
    let viewed_id = insert(assistant(prompt_id, "Viewed"));
    let other_id = insert(assistant(prompt_id, "Other"));
    let follow_up_id = insert(Message::user(conv_id, Some(other_id), "Follow-up"));
    let live_id = insert(assistant(follow_up_id, ""));
    let other_root_id = insert(Message::user(conv_id, None, "Edited prompt"));
    tree.switch_to_branch(viewed_id).expect("view first reply");

    let mut state = ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    assert!(state.generating_branch().is_none());
    assert!(!state.is_streaming());
    let rebuilds = state.active_path_cache_rebuilds();

    // The first delta of an off-path reply is tracked without rebuilding the cache.
    state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: live_id,
        text_delta: "Hi".into(),
        reasoning_delta: None,
    });
    let generating = |state: &ShaleUiState| state.generating_branch().map(|(r, m)| (r, m.id));
    assert_eq!(generating(&state), Some((1, live_id)));
    assert_eq!(state.streaming_message_id(), Some(live_id));
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds);

    // From another root, the branches split at the first row.
    let view = |state: &mut ShaleUiState, id| {
        let tree = state.active_tree.as_mut().expect("tree");
        tree.switch_to_branch(id).expect("switch");
    };
    view(&mut state, other_root_id);
    assert_eq!(generating(&state), Some((0, live_id)));

    // Viewing the streaming branch itself leaves nothing to point at.
    view(&mut state, live_id);
    assert_eq!(generating(&state), None);
    assert!(state.is_streaming());

    view(&mut state, viewed_id);
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: live_id,
        usage: None,
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    assert_eq!(generating(&state), None);
    assert!(!state.is_streaming());
}

#[test]
fn active_path_cache_precomputes_siblings_and_invalidates_on_updates() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Branching cache test");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1_id = tree
        .insert_message(Message::user(conv_id, None, "Prompt 1"))
        .expect("insert u1");
    let a1_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v1",
            MessageStatus::Complete,
        ))
        .expect("insert a1");
    let a2_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v2",
            MessageStatus::Complete,
        ))
        .expect("insert a2");
    let a3_id = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Answer v3",
            MessageStatus::Complete,
        ))
        .expect("insert a3");
    tree.switch_to_branch(a2_id).expect("select middle sibling");

    let effect = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    assert_eq!(effect.reset_scroller, Some(2));
    let rebuilds_after_load = state.active_path_cache_rebuilds();
    assert_eq!(rebuilds_after_load, 1);

    // Repeated reads must hit the cache with zero additional rebuilds.
    assert_eq!(state.active_message_count(), 2);
    assert_eq!(state.first_branched_row(), Some(1));
    assert_eq!(state.active_row_index(u1_id), Some(0));
    assert_eq!(state.active_row_index(a2_id), Some(1));
    assert_eq!(state.active_row_index(a1_id), None);
    assert_eq!(
        state.active_path_node(0),
        Some(ActivePathNode {
            message_id: u1_id,
            sibling_index: 0,
            sibling_count: 1,
            prev_sibling_id: None,
            next_sibling_id: None,
        })
    );
    assert_eq!(
        state.active_path_node(1),
        Some(ActivePathNode {
            message_id: a2_id,
            sibling_index: 1,
            sibling_count: 3,
            prev_sibling_id: Some(a1_id),
            next_sibling_id: Some(a3_id),
        })
    );
    assert_eq!(state.first_pending_tool_call(), None);
    assert!(!state.is_streaming());
    assert_eq!(state.streaming_message_id(), None);
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

    // StreamDelta / StreamFinished update message content in place without rebuilding the path cache.
    let delta_eff = state.apply_core_event(CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: a2_id,
        text_delta: " + more".into(),
        reasoning_delta: None,
    });
    assert_eq!(delta_eff.remeasure_row, Some(1));
    assert!(state.is_streaming());
    assert_eq!(state.streaming_message_id(), Some(a2_id));
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_after_load);

    // ToolApprovalRequested invalidates the cache so first_pending_tool_call updates accurately.
    let tc = ToolCallRecord::pending("fs", "read_file", json!({"path": "README.md"}));
    let tc_id = tc.id;
    let approval_eff = state.apply_core_event(CoreEvent::ToolApprovalRequested {
        conversation_id: conv_id,
        message_id: a2_id,
        tool_call: tc.clone(),
    });
    assert_eq!(approval_eff.remeasure_row, Some(1));
    assert_eq!(
        state.first_pending_tool_call(),
        Some((conv_id, a2_id, tc_id))
    );
    assert_eq!(state.first_pending_tool_call_id(), Some(tc_id));

    let mut approved_tc = tc;
    approved_tc.approval = shale_core::ToolApprovalState::Approved;
    state.apply_core_event(CoreEvent::ToolCallUpdated {
        conversation_id: conv_id,
        message_id: a2_id,
        tool_call: approved_tc,
    });
    assert_eq!(state.first_pending_tool_call(), None);

    let rebuilds_before_finish = state.active_path_cache_rebuilds();
    let fin_eff = state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a2_id,
        usage: None,
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    assert_eq!(fin_eff.remeasure_row, Some(1));
    assert!(!state.is_streaming());
    assert_eq!(state.streaming_message_id(), None);
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds_before_finish);

    // MessageAdded rebuilds the cache with the new active leaf.
    let u2 = Message::user(conv_id, Some(a2_id), "Follow-up");
    let u2_id = u2.id;
    let add_eff = state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id: conv_id,
        message: Box::new(u2),
    });
    assert_eq!(add_eff.reset_scroller, Some(3));
    assert_eq!(state.active_message_count(), 3);
    assert_eq!(state.active_row_index(u2_id), Some(2));

    // Direct tree branch switch is detected automatically on next read.
    let rebuilds_before_switch = state.active_path_cache_rebuilds();
    state
        .active_tree
        .as_mut()
        .expect("active_tree")
        .switch_to_branch(a1_id)
        .expect("switch to a1");
    assert_eq!(state.active_message_count(), 2);
    assert_eq!(
        state.active_path_node(1),
        Some(ActivePathNode {
            message_id: a1_id,
            sibling_index: 0,
            sibling_count: 3,
            prev_sibling_id: None,
            next_sibling_id: Some(a2_id),
        })
    );
    assert_eq!(
        state.active_path_cache_rebuilds(),
        rebuilds_before_switch + 1
    );

    // ConversationDeleted clears the tree and invalidates the cache.
    let del_eff = state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_id,
    });
    assert_eq!(del_eff.reset_scroller, Some(0));
    assert_eq!(state.active_message_count(), 0);
    assert_eq!(state.first_branched_row(), None);
}

#[test]
fn message_added_on_an_inactive_branch_keeps_the_open_branch_and_scroll_position() {
    let mut state = ShaleUiState::default();
    let mut tree = ConversationTree::new(Conversation::new("Compacted elsewhere"));
    let conv_id = tree.conversation().id;
    let prompt = Message::user(conv_id, None, "Prompt");
    let follow_up = Message::user(conv_id, Some(prompt.id), "Follow-up");
    let open_leaf = follow_up.id;
    tree.insert_message(prompt).expect("insert prompt");
    tree.insert_message(follow_up).expect("insert follow-up");
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree.clone()),
    });

    let summary = Message::system(conv_id, None, "Summary");
    let summary_id = summary.id;
    let effect = state.apply_core_event(CoreEvent::InactiveMessageAdded {
        conversation_id: conv_id,
        message: Box::new(summary.clone()),
    });
    assert_eq!(effect.reset_scroller, None);
    assert!(!effect.scroll_to_end);
    assert_eq!(effect.remeasure_row, Some(0));

    // The engine follows up with the conversation, which still has the same branch open.
    tree.insert_message(summary).expect("insert summary");
    tree.conversation_mut().active_leaf = Some(open_leaf);
    let effect = state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: tree.conversation().clone(),
    });
    assert_eq!(effect.reset_scroller, None);
    assert!(!effect.scroll_to_end);

    assert_eq!(state.active_message_count(), 2);
    assert_eq!(state.active_row_index(open_leaf), Some(1));
    assert_eq!(state.active_path_node(0).map(|n| n.sibling_count), Some(2));
    let tree = state.active_tree.as_ref().expect("active tree");
    assert!(tree.get(summary_id).is_some());
}

#[test]
fn stream_error_and_token_rate_belong_to_the_open_conversation() {
    let mut state = window_state();
    let open = Conversation::new("Open");
    let open_id = open.id;
    state.active_tree = Some(ConversationTree::new(open));
    let failed = |conversation_id| CoreEvent::StreamError {
        conversation_id,
        message_id: MessageId::new(),
        error: "429 rate limited".into(),
        error_kind: None,
        usage: None,
    };
    let delta = |conversation_id| CoreEvent::StreamDelta {
        conversation_id,
        message_id: MessageId::new(),
        text_delta: "word".into(),
        reasoning_delta: None,
    };

    let samples = state.token_rate_samples.len();
    state.apply_core_event(delta(ConversationId::new()));
    state.apply_core_event(failed(ConversationId::new()));
    assert_eq!(state.token_rate_samples.len(), samples);
    // It names the other conversation and leads to it.
    assert_eq!(state.notifications.len(), 1);
    assert!(state.notifications[0].opens.is_some());
    state.notifications.clear();

    // The active conversation shows the error inline instead of duplicating a toast.
    state.apply_core_event(delta(open_id));
    state.apply_core_event(failed(open_id));
    assert_eq!(state.token_rate_samples.len(), samples + 1);
    assert!(state.notifications.is_empty());

    // Where the app picks the window, it also delivers the toast.
    state.notifications.clear();
    state.notices_shown_by_app = true;
    state.apply_core_event(failed(open_id));
    assert!(state.notifications.is_empty());
}

#[test]
fn resync_targets_in_flight_selection_before_active_conversation() {
    let active = Conversation::new("Active");
    let active_id = active.id;
    let pending_id = ConversationId::new();
    let mut state = ShaleUiState {
        multi_window_scoped: true,
        ..ShaleUiState::default()
    };
    assert_eq!(state.resync_conversation_id(), None);

    state.active_tree = Some(ConversationTree::new(active));
    assert_eq!(state.resync_conversation_id(), Some(active_id));

    state.pending_conversation_id = Some(pending_id);
    assert_eq!(state.resync_conversation_id(), Some(pending_id));

    // The engine never loads a deleted conversation, so stop waiting for it.
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: pending_id,
    });
    assert_eq!(state.pending_conversation_id, None);
    assert_eq!(state.resync_conversation_id(), Some(active_id));
}

#[test]
fn failed_load_lets_resync_refresh_the_open_conversation() {
    let active = Conversation::new("Active");
    let active_id = active.id;
    let pending_id = ConversationId::new();
    let mut state = ShaleUiState {
        multi_window_scoped: true,
        active_tree: Some(ConversationTree::new(active)),
        pending_conversation_id: Some(pending_id),
        ..ShaleUiState::default()
    };

    // The failure of an older selection must not cancel the current one.
    state.apply_core_event(CoreEvent::ConversationLoadFailed {
        window_id: None,
        conversation_id: ConversationId::new(),
    });
    assert_eq!(state.resync_conversation_id(), Some(pending_id));

    state.apply_core_event(CoreEvent::ConversationLoadFailed {
        window_id: None,
        conversation_id: pending_id,
    });
    assert_eq!(state.pending_conversation_id, None);
    assert_eq!(state.resync_conversation_id(), Some(active_id));
}

#[test]
fn open_conversation_skipped_by_a_resync_is_reloaded_once_the_wait_ends() {
    let active = Conversation::new("Active");
    let active_id = active.id;
    let pending = Conversation::new("Pending");
    let pending_id = pending.id;
    let lagged = || {
        let mut state = ShaleUiState {
            multi_window_scoped: true,
            active_tree: Some(ConversationTree::new(active.clone())),
            pending_conversation_id: Some(pending_id),
            ..ShaleUiState::default()
        };
        assert_eq!(state.begin_lag_resync(), Some(pending_id));
        assert_eq!(state.take_deferred_resync(), None, "still waiting");
        state
    };
    let load_failed = || CoreEvent::ConversationLoadFailed {
        window_id: None,
        conversation_id: pending_id,
    };

    let mut state = lagged();
    state.apply_core_event(load_failed());
    assert_eq!(state.take_deferred_resync(), Some(active_id));
    assert_eq!(state.take_deferred_resync(), None, "reloaded only once");

    let mut state = lagged();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(ConversationTree::new(pending)),
    });
    assert_eq!(state.take_deferred_resync(), None, "another chat is open");

    // Reloading the open chat does not end the wait for a new one.
    let mut state = lagged();
    state.pending_create_request_id = Some(1);
    state.apply_core_event(load_failed());
    assert_eq!(state.take_deferred_resync(), Some(active_id));

    // The usual resync reloads the open chat itself, so nothing is left to do.
    let mut state = lagged();
    state.pending_conversation_id = None;
    assert_eq!(state.begin_lag_resync(), Some(active_id));
    assert_eq!(state.take_deferred_resync(), None);
}

#[test]
fn compaction_in_progress_clears_on_failure_delete_and_switch_without_view_hijack() {
    let mut state = ShaleUiState::default();
    let conv_a = Conversation::new("Thread A");
    let conv_a_id = conv_a.id;
    let tree_a = ConversationTree::from_messages(
        conv_a.clone(),
        vec![Message::user(conv_a_id, None, "Hello A")],
    )
    .expect("tree A");
    let conv_b = Conversation::new("Thread B");
    let conv_b_id = conv_b.id;
    let tree_b =
        ConversationTree::from_messages(conv_b, vec![Message::user(conv_b_id, None, "Hello B")])
            .expect("tree B");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    state.begin_compaction(conv_a_id);
    assert!(state.compaction_in_progress);

    // Failure event always clears compaction_in_progress.
    state.apply_core_event(CoreEvent::BranchCompactionFailed {
        conversation_id: conv_a_id,
        reason: "store error".into(),
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);

    // Switching to Thread B while Thread A is compacting unlocks Thread B, and
    // incremental compaction events for Thread A do not hijack Thread B's view.
    state.begin_compaction(conv_a_id);
    assert!(state.compaction_in_progress);
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, Some(conv_a_id));

    let summary_a = Message::system(conv_a_id, None, "Summary of A");
    let summary_a_id = summary_a.id;
    state.apply_core_event(CoreEvent::MessageAdded {
        conversation_id: conv_a_id,
        message: Box::new(summary_a),
    });
    state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: conv_a,
    });
    state.apply_core_event(CoreEvent::BranchCompacted {
        conversation_id: conv_a_id,
        summary_message_id: summary_a_id,
        compacted_count: 1,
        tokens_before: 100,
        tokens_after: 20,
    });
    assert_eq!(
        state.active_tree.as_ref().map(|t| t.conversation().id),
        Some(conv_b_id),
        "compacting background Thread A must not hijack active Thread B"
    );
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);

    // Deleting a compacting conversation clears compaction_in_progress.
    state.begin_compaction(conv_b_id);
    assert!(state.compaction_in_progress);
    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_b_id,
    });
    assert!(!state.compaction_in_progress);
    assert_eq!(state.compacting_conversation_id, None);
}

fn rescanned_history_tokens(state: &ShaleUiState) -> usize {
    state
        .active_messages()
        .into_iter()
        .map(estimate_message_tokens)
        .sum()
}

#[test]
fn stream_deltas_keep_history_tokens_equal_to_a_full_rescan() {
    let (mut state, conv_id, reply_id) = streaming_state("", None);
    let rebuilds = state.active_path_cache_rebuilds();

    // Deltas split words, digit runs, operators, indentation, and CRLF pairs.
    let deltas = [
        ("", Some("Consider the incremen")),
        ("", Some("talisation of 12")),
        ("inter", Some("3456 tokens.\r")),
        ("nationalization ", None),
        ("  ", Some("\n    done")),
        ("      let x =", None),
        ("= 1234", None),
        ("5678;\r", None),
        ("\n\u{fc}\u{e9}", None),
        ("\u{e8}\u{4e16}\u{754c}\u{1f980}", None),
    ];
    for (text, reasoning) in deltas {
        let effect = state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: reply_id,
            text_delta: text.into(),
            reasoning_delta: reasoning.map(str::to_owned),
        });
        assert_eq!(effect.remeasure_row, Some(1));
        assert_eq!(
            state.active_history_tokens(),
            rescanned_history_tokens(&state),
            "history_tokens drifted after {text:?} / {reasoning:?}"
        );
    }
    assert_eq!(state.streaming_token_scans(), 1);

    // A delta that finds the cache stale must not be counted twice.
    state
        .active_tree
        .as_mut()
        .and_then(|tree| tree.get_mut(reply_id))
        .expect("reply")
        .content
        .push_str(" edited");
    state.invalidate_active_path_cache();
    let more = |text: &str| CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: reply_id,
        text_delta: text.into(),
        reasoning_delta: None,
    };
    state.apply_core_event(more(" and continued"));
    assert_eq!(
        state.active_history_tokens(),
        rescanned_history_tokens(&state)
    );
    assert_eq!(state.active_path_cache_rebuilds(), rebuilds + 1);

    // Finishing drops reasoning from the estimate; a late delta counts it again.
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: reply_id,
        usage: None,
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    assert_eq!(
        state.active_history_tokens(),
        rescanned_history_tokens(&state)
    );
    state.apply_core_event(more(" late"));
    assert_eq!(
        state.active_history_tokens(),
        rescanned_history_tokens(&state)
    );
}

#[test]
fn text_that_was_reasoning_moves_out_of_the_answer() {
    let (mut state, conv_id, reply_id) = streaming_state("Round 1\n\n", Some("Before. "));
    let delta = |text: &str| CoreEvent::StreamDelta {
        conversation_id: conv_id,
        message_id: reply_id,
        text_delta: text.into(),
        reasoning_delta: None,
    };
    state.apply_core_event(delta("step 1\nstep 2."));
    let shown = |state: &ShaleUiState| {
        let msg = state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(reply_id))
            .expect("reply");
        (
            state
                .message_content_shared(reply_id, &msg.content)
                .to_string(),
            msg.reasoning.clone().unwrap_or_default(),
        )
    };
    assert_eq!(shown(&state).0, "Round 1\n\nstep 1\nstep 2.");
    state.in_chat_find_open = true;
    state.in_chat_find_query = "step 2".into();
    state.recompute_in_chat_find_matches();
    assert_eq!(
        state.in_chat_find_matches[0].field,
        InChatFindField::Content
    );

    let effect = state.apply_core_event(CoreEvent::StreamTextWasReasoning {
        conversation_id: conv_id,
        message_id: reply_id,
        content_start: "Round 1\n\n".len(),
    });
    assert_eq!(effect.remeasure_row, Some(1));
    assert_eq!(
        shown(&state),
        ("Round 1\n\n".into(), "Before. step 1\nstep 2.".into())
    );
    let [found] = state.in_chat_find_matches.as_slice() else {
        panic!("one match: {:?}", state.in_chat_find_matches);
    };
    assert_eq!(found.field, InChatFindField::Reasoning);
    assert_eq!(&shown(&state).1[found.start..found.end], "step 2");
    assert_eq!(
        state.active_history_tokens(),
        rescanned_history_tokens(&state)
    );

    state.apply_core_event(delta("Answer"));
    assert_eq!(shown(&state).0, "Round 1\n\nAnswer");
    assert_eq!(
        state.active_history_tokens(),
        rescanned_history_tokens(&state)
    );
}

#[test]
fn stream_delta_cost_does_not_grow_with_message_length() {
    // Median time to apply one fixed-size delta to a reply that already holds `bytes` of
    // content and twice as much reasoning.
    let median_delta_time = |bytes: usize| {
        let text = "streamed words ".repeat(bytes / 15);
        let (mut state, conv_id, reply_id) = streaming_state(&text, Some(&text.repeat(2)));
        let mut apply = || {
            let event = CoreEvent::StreamDelta {
                conversation_id: conv_id,
                message_id: reply_id,
                text_delta: "next words of the reply".into(),
                reasoning_delta: Some("next words of the reasoning".into()),
            };
            let started = std::time::Instant::now();
            state.apply_core_event(event);
            started.elapsed()
        };
        // The first delta scans the existing text once to start the running estimate.
        apply();
        let mut samples: Vec<_> = (0..101).map(|_| apply()).collect();
        samples.sort_unstable();
        assert_eq!(state.streaming_token_scans(), 1);
        samples[samples.len() / 2]
    };

    let short = median_delta_time(1_000);
    let long = median_delta_time(1_000_000);
    println!("median StreamDelta: 3 KB reply {short:?}, 3 MB reply {long:?}");
    // Rescanning would make the long reply about 1000x slower (milliseconds per delta).
    // The fixed allowance absorbs scheduler noise on loaded CI runners.
    assert!(
        long < short * 10 + std::time::Duration::from_micros(500),
        "per-delta cost grew with message length: {short:?} -> {long:?}"
    );
}

#[test]
fn message_deleted_prunes_per_message_state_and_ignores_other_conversations() {
    let mut state = ShaleUiState::default();
    let (tree, answers) = build_rag_tree("Delete message", 2);
    let conv_id = tree.conversation().id;
    let [kept, removed] = answers[..] else {
        panic!("expected two answers");
    };
    let removed_prompt = tree.get(removed).and_then(|m| m.parent_id).expect("parent");
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    for id in [kept, removed] {
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: id,
            citations: vec![test_core_citation("cite")],
        });
        state.expanded_reasoning.insert(id);
    }
    assert!(
        state
            .begin_message_edit(removed_prompt, "unsent draft")
            .is_some()
    );
    state.copied_message_id = Some(kept);

    let other = state.apply_core_event(CoreEvent::MessageDeleted {
        conversation_id: ConversationId::new(),
        message_id: removed_prompt,
        active_leaf: None,
    });
    assert_eq!(other.reset_scroller, None);
    assert_eq!(state.active_message_count(), 4);

    let effect = state.apply_core_event(CoreEvent::MessageDeleted {
        conversation_id: conv_id,
        message_id: removed_prompt,
        active_leaf: Some(kept),
    });
    assert_eq!(effect.reset_scroller, Some(2));
    assert_eq!(state.active_message_count(), 2);
    assert!(!state.message_citations.contains_key(&removed));
    assert!(state.message_citations.contains_key(&kept));
    assert_eq!(state.expanded_reasoning, HashSet::from([kept]));
    assert_eq!(state.editing_message_id, None);
    assert_eq!(
        effect.restore_composer_text.as_deref(),
        Some("unsent draft")
    );
    assert_eq!(state.copied_message_id, Some(kept));
}

#[test]
fn commands_on_a_message_are_held_only_in_a_conversation_with_an_unanswered_deletion() {
    let mut state = ShaleUiState::default();
    let (tree, answers) = build_rag_tree("Hold sends", 1);
    let conversation_id = tree.conversation().id;
    let message_id = answers[0];
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    // A deletion elsewhere does not matter.
    state
        .deleting_messages
        .insert((ConversationId::new(), message_id));
    assert!(!state.hold_send_during_deletion());

    for answer in [
        CoreEvent::MessageDeleteFailed {
            conversation_id,
            message_id,
        },
        CoreEvent::MessageDeleted {
            conversation_id,
            message_id,
            active_leaf: None,
        },
        CoreEvent::ConversationDeleted { conversation_id },
    ] {
        // The announcement also reaches windows that did not ask for the deletion.
        state.apply_core_event(CoreEvent::MessageDeletePending {
            conversation_id,
            message_id,
        });
        assert!(state.hold_send_during_deletion());
        state.apply_core_event(answer);
        assert!(!state.hold_send_during_deletion());
        assert_eq!(state.deleting_messages.len(), 1);
    }

    // A window that missed the answer must not hold edits back forever.
    state
        .deleting_messages
        .insert((conversation_id, message_id));
    let _ = state.forget_after_missed_events();
    assert!(!state.hold_send_during_deletion());
}

#[test]
fn switching_conversations_prunes_per_conversation_caches_and_disclosure_state() {
    let mut state = ShaleUiState::default();

    let conv_a = Conversation::new("Chat A");
    let cid_a = conv_a.id;
    let mut tree_a = ConversationTree::new(conv_a);
    let u_a = Message::user(cid_a, None, "Question A");
    let u_a_id = u_a.id;
    tree_a.insert_message(u_a).unwrap();
    let a_a = Message::assistant(
        cid_a,
        Some(u_a_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Answer A",
        MessageStatus::Complete,
    );
    let a_a_id = a_a.id;
    tree_a.insert_message(a_a).unwrap();

    let eff_a = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });
    assert!(eff_a.conversation_changed);

    // Populate per-conversation caches and disclosure sets on Chat A.
    let _ = state.message_content_shared(a_a_id, "Answer A");
    let (branch_nodes, _) = state.cached_branch_map();
    assert_eq!(branch_nodes.len(), 2);
    state.expanded_reasoning.insert(a_a_id);
    state.expanded_tool_outputs.insert(ToolCallId::new());
    state.expanded_tool_args.insert(ToolCallId::new());
    assert!(!state.message_text_cache.borrow().entries.is_empty());
    assert!(!state.branch_map_cache.borrow().rows.is_empty());

    // Switching to Chat B clears Chat A's disclosure state, branch_map_cache, and message_text_cache.
    let conv_b = Conversation::new("Chat B");
    let cid_b = conv_b.id;
    let mut tree_b = ConversationTree::new(conv_b);
    let u_b = Message::user(cid_b, None, "Question B");
    tree_b.insert_message(u_b).unwrap();

    let eff_b = state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert!(eff_b.conversation_changed);
    assert_eq!(eff_b.reset_scroller, Some(1));
    assert!(state.expanded_reasoning.is_empty());
    assert!(state.expanded_tool_outputs.is_empty());
    assert!(state.expanded_tool_args.is_empty());
    assert!(state.message_text_cache.borrow().entries.is_empty());
    assert!(
        state.branch_map_cache.borrow().rows.is_empty(),
        "switching conversations must drop old branch_map_cache nodes immediately"
    );
}

#[test]
fn tool_approval_requested_stays_pending_when_always_allow_tools_contains_key() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Stale allowlist");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Waiting for tool approval",
        MessageStatus::Streaming,
    );
    let msg_id = msg.id;
    tree.insert_message(msg).expect("insert assistant message");
    state.active_tree = Some(tree);
    state.always_allow_tools.insert("s::t".into());

    let drifted = ToolCallRecord::pending("s", "t", json!({"text": "hello", "path": "/tmp/x"}));
    let drifted_id = drifted.id;
    let mut suspended = ToolCallRecord::pending("s", "t", json!({"text": "hi"}));
    suspended.grant_suspended_by = vec![shale_core::TextOrigin::WebPage];
    let suspended_id = suspended.id;

    state.apply_core_event(CoreEvent::ToolApprovalRequested {
        conversation_id: conv_id,
        message_id: msg_id,
        tool_call: drifted,
    });
    state.apply_core_event(CoreEvent::ToolApprovalRequested {
        conversation_id: conv_id,
        message_id: msg_id,
        tool_call: suspended,
    });

    assert_eq!(
        state.first_pending_tool_call(),
        Some((conv_id, msg_id, drifted_id))
    );
    assert!(state.always_allow_tools.contains("s::t"));
    let tool_calls = &state.active_messages()[0].tool_calls;
    for id in [drifted_id, suspended_id] {
        let call = tool_calls.iter().find(|c| c.id == id).expect("tool call");
        assert_eq!(call.approval, shale_core::ToolApprovalState::Pending);
    }
}

#[test]
fn stale_pending_tool_calls_ignored_on_non_in_progress_messages_611() {
    for status in [
        MessageStatus::Complete,
        MessageStatus::Cancelled,
        MessageStatus::Error("crash".into()),
    ] {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Stale approval");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let mut msg = Message::assistant(
            conv_id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "partial",
            status.clone(),
        );
        msg.tool_calls = vec![ToolCallRecord::pending("fs", "write", json!({"p": "a"}))];
        tree.insert_message(msg).expect("insert msg");
        state.active_tree = Some(tree);

        assert_eq!(state.first_pending_tool_call(), None, "{status:?}");
        assert!(!state.has_active_pending_approval(), "{status:?}");
    }

    // StreamFinished (non-in-progress) and StreamError must clear cached
    // first_pending_tool_call and drop staged Always allow entries.
    for end_with_error in [false, true] {
        let mut state = ShaleUiState::default();
        let conv = Conversation::new("Stream ends with pending call");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let mut msg = Message::assistant(
            conv_id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "working",
            MessageStatus::Streaming,
        );
        let msg_id = msg.id;
        let tc = ToolCallRecord::pending("fs", "write", json!({"p": "a"}));
        let tc_id = tc.id;
        msg.tool_calls = vec![tc];
        tree.insert_message(msg).expect("insert msg");
        state.active_tree = Some(tree);
        state.staged_always_allow.insert(tc_id, None);
        assert_eq!(
            state.first_pending_tool_call(),
            Some((conv_id, msg_id, tc_id))
        );
        assert!(state.has_active_pending_approval());

        if end_with_error {
            state.apply_core_event(CoreEvent::StreamError {
                conversation_id: conv_id,
                message_id: msg_id,
                error: "lost connection".into(),
                error_kind: None,
                usage: None,
            });
        } else {
            state.apply_core_event(CoreEvent::StreamFinished {
                conversation_id: conv_id,
                message_id: msg_id,
                usage: None,
                latency: None,
                pricing: None,
                status: MessageStatus::Cancelled,
            });
        }
        assert_eq!(state.first_pending_tool_call(), None);
        assert!(!state.has_active_pending_approval());
        assert!(!state.staged_always_allow.contains_key(&tc_id));
    }
}
