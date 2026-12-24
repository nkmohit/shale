//! Tests of the inspector, its branch map and the artifact pane.

use shale_core::{
    Conversation, ConversationTree, CoreEvent, DEFAULT_MODEL_ID, Message, MessageStatus,
    ProviderKind, TokenUsage,
};

use super::super::ShaleUiState;
use super::super::artifacts::{ArtifactPaneState, ArtifactViewMode};

#[test]
fn responsive_inspector_auto_collapses_below_breakpoint_and_respects_manual_toggles() {
    let mut state = ShaleUiState::default();
    // Inspector is hidden by default across all viewports.
    assert!(state.inspector_collapsed);
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Opening while wide should NOT pin the inspector open for narrow widths.
    state.toggle_inspector_for_width(1440.0);
    assert!(!state.inspector_collapsed);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Closing and re-opening while wide keeps narrow auto-collapse intact.
    state.toggle_inspector_for_width(1440.0);
    assert!(state.inspector_collapsed);
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    state.toggle_inspector_for_width(1440.0);
    assert!(!state.inspector_collapsed);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Manually opening while narrow pins it open across narrow resizes.
    state.toggle_inspector_for_width(1024.0);
    assert!(!state.inspector_collapsed);
    assert!(state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1024.0));
    assert!(!state.effective_inspector_collapsed_for_width(900.0));

    // Widening past the breakpoint clears the narrow pin so shrinking again auto-hides.
    state.sync_responsive_inspector_for_width(1440.0);
    assert!(!state.inspector_user_pinned_open);
    assert!(!state.effective_inspector_collapsed_for_width(1440.0));
    assert!(state.effective_inspector_collapsed_for_width(1024.0));

    // Manually closing while wide stays closed across narrow and wide resizes.
    state.toggle_inspector_for_width(1440.0);
    state.sync_responsive_inspector_for_width(1024.0);
    state.sync_responsive_inspector_for_width(1440.0);
    assert!(state.effective_inspector_collapsed_for_width(1024.0));
    assert!(state.effective_inspector_collapsed_for_width(1440.0));
}

#[test]
fn branch_map_cache_and_usage_skip_rebuilds_on_stream_deltas() {
    let mut state = ShaleUiState::default();
    let conv = Conversation::new("Branched");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);

    let u1 = Message::user(conv_id, None, "Compare schedulers");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");

    let a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "First branch",
        MessageStatus::Complete,
    );
    tree.insert_message(a1).expect("insert branch 1");

    let a2 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let a2_id = a2.id;
    tree.insert_message(a2).expect("insert branch 2");

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    let (nodes, forks) = state.cached_branch_map();
    assert_eq!(nodes.len(), 3);
    assert_eq!(forks, 1);
    let branch_rebuilds = state.branch_map_cache_rebuilds();
    let path_rebuilds = state.active_path_cache_rebuilds();
    assert_eq!(branch_rebuilds, 1);

    // 50 streaming deltas must NOT rebuild branch map or active path caches.
    for i in 0..50 {
        state.apply_core_event(CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: a2_id,
            text_delta: format!("word{i} "),
            reasoning_delta: None,
        });
        let _ = state.cached_branch_map();
        let _ = state.active_path_usage_and_cost();
    }
    assert_eq!(
        state.branch_map_cache_rebuilds(),
        branch_rebuilds,
        "StreamDelta must not recompute inspector branch map"
    );
    assert_eq!(
        state.active_path_cache_rebuilds(),
        path_rebuilds,
        "StreamDelta must not rebuild active path cache"
    );

    // StreamFinished updates cached usage/cost and refreshes branch map once.
    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id: conv_id,
        message_id: a2_id,
        usage: Some(TokenUsage {
            input_tokens: 1_000,
            output_tokens: 250,
            cached_tokens: 200,
            reasoning_tokens: 0,
            ..TokenUsage::default()
        }),
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    let (usage, cost) = state.active_path_usage_and_cost();
    assert_eq!(usage.input_tokens, 1_000);
    assert_eq!(usage.output_tokens, 250);
    assert!(cost > 0.0);

    let (nodes_after, forks_after) = state.cached_branch_map();
    assert_eq!(nodes_after.len(), 3);
    assert_eq!(forks_after, 1);
    assert_eq!(state.branch_map_cache_rebuilds(), branch_rebuilds + 1);
    assert!(
        nodes_after
            .iter()
            .any(|row| row.message_id == a2_id && row.is_active_leaf)
    );
    let finished = state
        .active_tree
        .as_ref()
        .and_then(|tree| tree.get(a2_id))
        .expect("finished message");
    assert!(finished.preview_line(64).starts_with("word0"));
}

#[test]
fn collapsing_the_inspector_for_the_artifact_pane_is_never_saved() {
    let mut state = ShaleUiState {
        inspector_collapsed: true,
        ..ShaleUiState::default()
    };
    state.artifact_pane.open = true;
    state.artifact_pane.set_width(650.0);
    state.artifact_pane.restore_inspector_on_close = true;

    let saved = state.to_preferences();
    assert!(!saved.inspector_collapsed);
    let mut relaunched = ShaleUiState::default();
    relaunched.apply_core_event(CoreEvent::PreferencesLoaded { preferences: saved });
    assert!(!relaunched.inspector_collapsed);
    assert!(relaunched.artifact_pane.open);
    assert_eq!(relaunched.artifact_pane.width_px, 650.0);

    // Showing and hiding it by hand meanwhile is the user's own choice.
    state.toggle_inspector_for_width(1_200.0);
    assert!(!state.to_preferences().inspector_collapsed);
    state.toggle_inspector_for_width(1_200.0);
    assert!(state.to_preferences().inspector_collapsed);
}

#[test]
fn artifact_pane_state_resets_on_conversation_switch_delete_and_branch_switch() {
    let mut state = ShaleUiState::default();

    // Conversation A with two revisions of `app.rs` on branch 1 and a single-revision
    // sibling branch 2 (where `can_diff == false`).
    let conv_a = Conversation::new("Conv A");
    let conv_a_id = conv_a.id;
    let mut tree_a = ConversationTree::new(conv_a.clone());
    let u1_id = tree_a
        .insert_message(Message::user(conv_a_id, None, "write app.rs"))
        .unwrap();
    let a1_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:app.rs\nfn main() {\n    println!(\"v1\");\n}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    let a2_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(a1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:app.rs\nfn main() {\n    println!(\"v2\");\n}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    // Sibling branch off u1 with only a single plain-text code block (no diff, no preview).
    let a_alt_id = tree_a
        .insert_message(Message::assistant(
            conv_a_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:other.rs\nfn alt() {}\n```",
            MessageStatus::Complete,
        ))
        .unwrap();
    tree_a.conversation_mut().active_leaf = Some(a2_id);

    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_a),
    });

    // Populate artifact pane with ad-hoc block, selection, hunk, and SplitDiff view mode.
    let ad_hoc =
        shale_core::ArtifactHistory::from_ad_hoc(a2_id, 0, Some("rust"), "let x = 1;", true);
    state.artifact_pane.open = true;
    state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
    state.artifact_pane.selected_artifact_id = Some("file:app.rs".to_owned());
    state.artifact_pane.selected_version_idx = 1;
    state.artifact_pane.view_mode = ArtifactViewMode::SplitDiff;
    state.artifact_pane.active_hunk_idx = 2;
    state.artifact_pane.select_line(3, false);

    // 1. Branch switch within Conv A to `a_alt` clears ad_hoc, line selection, hunk,
    // missing selected_artifact_id, and clamps SplitDiff -> Code since `other.rs` has only v1.
    let mut updated_conv_a = conv_a;
    updated_conv_a.active_leaf = Some(a_alt_id);
    state.apply_core_event(CoreEvent::ConversationUpdated {
        conversation: updated_conv_a,
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert_eq!(state.artifact_pane.selected_version_idx, 0);
    assert_eq!(state.artifact_pane.active_hunk_idx, 0);
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

    // 2. Switching to Conversation B clears ad_hoc_artifact and all selection state.
    state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
        a_alt_id,
        0,
        Some("python"),
        "print(1)",
        true,
    ));
    state.artifact_pane.selected_artifact_id = Some("file:other.rs".to_owned());
    state.artifact_pane.selected_version_idx = 3;
    state.artifact_pane.view_mode = ArtifactViewMode::Preview;
    state.artifact_pane.active_hunk_idx = 1;
    state.artifact_pane.select_line(1, false);

    let conv_b = Conversation::new("Conv B");
    let conv_b_id = conv_b.id;
    let tree_b = ConversationTree::new(conv_b);
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree_b),
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert_eq!(state.artifact_pane.selected_version_idx, 0);
    assert_eq!(state.artifact_pane.active_hunk_idx, 0);
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);

    // 3. Deleting the active conversation clears stale ad_hoc_artifact and selection state.
    state.artifact_pane.ad_hoc_artifact = Some(shale_core::ArtifactHistory::from_ad_hoc(
        a_alt_id,
        0,
        Some("python"),
        "print(2)",
        true,
    ));
    state.artifact_pane.selected_artifact_id = Some("stale".to_owned());
    state.artifact_pane.view_mode = ArtifactViewMode::UnifiedDiff;
    state.artifact_pane.select_line(2, false);

    state.apply_core_event(CoreEvent::ConversationDeleted {
        conversation_id: conv_b_id,
    });
    assert!(state.artifact_pane.ad_hoc_artifact.is_none());
    assert!(state.artifact_pane.selected_artifact_id.is_none());
    assert!(state.artifact_pane.selected_line_range().is_none());
    assert_eq!(state.artifact_pane.view_mode, ArtifactViewMode::Code);
}

#[test]
fn opened_snippet_stays_open_when_its_reply_ends_and_it_joins_an_earlier_artifact() {
    let code: String = (0..15).map(|n| format!("value_{n} = {n}\n")).collect();
    let edited = code.replace("value_3 = 3", "value_3 = 33");
    let mut tree = ConversationTree::new(Conversation::new("Join"));
    let conversation_id = tree.conversation().id;
    let mut parent = None;
    for (content, status) in [
        (format!("```python\n{code}```"), MessageStatus::Complete),
        (format!("```py\n{edited}```"), MessageStatus::Streaming),
    ] {
        parent = Some(
            tree.insert_message(Message::assistant(
                conversation_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                content,
                status,
            ))
            .unwrap(),
        );
    }
    let mut state = ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    let streaming = state.branch_artifacts();
    assert_eq!(streaming.len(), 2);
    state.artifact_pane.open = true;
    state.artifact_pane.selected_artifact_id = Some(streaming[1].id.clone());

    state.apply_core_event(CoreEvent::StreamFinished {
        conversation_id,
        message_id: parent.unwrap(),
        usage: None,
        latency: None,
        pricing: None,
        status: MessageStatus::Complete,
    });
    assert_eq!(state.branch_artifacts().len(), 1);
    let (history, revision) = state.active_artifact_revision().expect("still open");
    assert_eq!(history.version_count(), 2);
    assert_eq!(revision.version, 2);
    assert!(revision.content.contains("value_3 = 33"));
}

#[test]
fn artifact_pane_effective_view_mode_clamps_unsupported_modes() {
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::UnifiedDiff, false, false),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, false, true),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, true, false),
        ArtifactViewMode::Code
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::SplitDiff, true, false),
        ArtifactViewMode::SplitDiff
    );
    assert_eq!(
        ArtifactPaneState::effective_view_mode(ArtifactViewMode::Preview, false, true),
        ArtifactViewMode::Preview
    );
}
