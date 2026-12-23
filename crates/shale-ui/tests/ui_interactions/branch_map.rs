//! Inspector branch map: complete at every conversation size, windowed around the active leaf.

use std::time::Duration;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ScrollDelta, TestAppContext, Window, point, px};
use shale_core::{
    AppCommand, Conversation, ConversationTree, DEFAULT_MODEL_ID, Message, MessageId,
    MessageStatus, ProviderKind,
};

use super::helpers::mount_window;

/// A chat of `turns` user/assistant turns whose user message in turn `edited_turn` was edited
/// afterwards. Returns the tree with the edited branch active, the original message and the edit.
fn chat_with_edited_turn(
    turns: usize,
    edited_turn: usize,
) -> (ConversationTree, MessageId, MessageId) {
    let conversation = Conversation::new("Long chat");
    let conversation_id = conversation.id;
    let mut tree = ConversationTree::new(conversation);
    let mut parent = None;
    let mut original = None;
    let assistant = |parent, text: String| {
        Message::assistant(
            conversation_id,
            Some(parent),
            ProviderKind::Anthropic,
            DEFAULT_MODEL_ID,
            text,
            MessageStatus::Complete,
        )
    };
    for turn in 0..turns {
        let user = Message::user(conversation_id, parent, format!("question {turn}"));
        let user_id = tree.insert_message(user).expect("insert question");
        if turn == edited_turn {
            original = Some(user_id);
        }
        let answer = assistant(user_id, format!("answer {turn}"));
        parent = Some(tree.insert_message(answer).expect("insert answer"));
    }
    let original = original.expect("edited turn exists");
    let edited = tree
        .edit_and_branch(original, "edited question".into(), Vec::new())
        .expect("edit question");
    tree.insert_message(assistant(edited, "edited answer".into()))
        .expect("insert edited answer");
    (tree, original, edited)
}

fn state_with(tree: ConversationTree) -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    state.inspector_collapsed = false;
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state
}

fn row_of(state: &shale_ui::ShaleUiState, id: MessageId) -> usize {
    let (rows, _) = state.cached_branch_map();
    rows.iter()
        .position(|row| row.message_id == id)
        .expect("message is in the branch map")
}

fn rendered_rows(window: &Window, total: usize) -> Vec<usize> {
    (0..total)
        .filter(|&ix| window.try_find(("branch-map-node", ix)).is_some())
        .collect()
}

#[test]
fn branch_map_lists_active_leaf_and_every_fork_at_any_size() {
    // 62 messages is the reported case; 200 and 202 sit on both sides of the old cutoff.
    for turns in [30, 99, 100, 300] {
        for edited_turn in [0, turns / 2, turns - 1] {
            let (tree, original, edited) = chat_with_edited_turn(turns, edited_turn);
            let total = tree.len();
            let leaf = tree.conversation().active_leaf;
            let mut state = state_with(tree);
            let (rows, forks) = state.cached_branch_map();
            assert_eq!(rows.len(), total);
            assert_eq!(forks, 1, "one edit is one fork ({total} messages)");
            let leaf_row = state.branch_map_active_leaf_row().expect("leaf row");
            assert_eq!(Some(rows[leaf_row].message_id), leaf);

            let original_row = rows[row_of(&state, original)];
            let edited_row = rows[row_of(&state, edited)];
            assert_eq!(
                (original_row.sibling_index, original_row.sibling_count),
                (0, 2)
            );
            assert_eq!((edited_row.sibling_index, edited_row.sibling_count), (1, 2));
            assert!(!original_row.is_on_active_path && edited_row.is_on_active_path);

            // The fork count describes the tree, so it must not depend on the active branch.
            let tree = state.active_tree.as_mut().expect("tree");
            tree.switch_to_branch(original).expect("switch");
            state.rebuild_active_path_cache();
            assert_eq!(state.cached_branch_map().1, 1);
        }
    }
}

#[gpui_kit::test]
fn branch_map_shows_leaf_and_switches_to_fork_sibling(cx: &mut TestAppContext) {
    for turns in [30, 300] {
        let (tree, original, edited) = chat_with_edited_turn(turns, turns - 1);
        let total = tree.len();
        let state = state_with(tree);
        let original_row = row_of(&state, original);
        let edited_row = row_of(&state, edited);
        let leaf_row = state.branch_map_active_leaf_row().expect("leaf row");
        let (handle, view, commands) = mount_window(cx, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            for (row, label) in [
                (
                    original_row,
                    format!("user: question {} (branch 1/2)", turns - 1),
                ),
                (edited_row, "user: edited question (branch 2/2)".to_owned()),
                (leaf_row, "assistant: edited answer".to_owned()),
            ] {
                let node = window
                    .try_find(("branch-map-node", row))
                    .unwrap_or_else(|| panic!("row {row} of {total} must be rendered"));
                assert_eq!(node.label().map(|l| l.to_string()), Some(label));
            }

            // Bring the map into the Inspector's viewport, then click the inactive sibling.
            window.scroll(
                "shale-inspector",
                ScrollDelta::Pixels(point(px(0.), px(-5_000.))),
                cx,
            );
            window.click(("branch-map-node", original_row), cx);
            let view = view.read(cx);
            let active = view.state().active_tree.as_ref().expect("tree");
            let path = active.current_active_path();
            assert!(path.iter().any(|message| message.id == original));
            assert!(path.iter().all(|message| message.id != edited));
        })
        .expect("window update");
        assert!(
            commands
                .lock()
                .expect("commands")
                .iter()
                .any(|command| matches!(
                    command,
                    AppCommand::SelectBranchNode { message_id, .. } if *message_id == original
                ))
        );
    }
}

#[gpui_kit::test]
fn branch_map_renders_bounded_rows_and_scrolls_independently(cx: &mut TestAppContext) {
    let (tree, _, _) = chat_with_edited_turn(5_000, 4_999);
    let total = tree.len();
    assert!(total > 10_000);
    let (handle, view, _) = mount_window(cx, state_with(tree));

    let map_top = |window: &Window| window.find("branch-map").bounds().origin.y;
    let wheel = |delta_y: f32| ScrollDelta::Pixels(point(px(0.), px(delta_y)));

    let rows = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let rows = rendered_rows(window, total);
            assert!(!rows.is_empty() && rows.len() <= 16, "rendered {rows:?}");
            assert!(rows.contains(&(total - 1)), "active leaf is visible");

            // The map rests at its bottom end, so wheeling down is handed to the Inspector.
            let initial_top = map_top(window);
            window.scroll("branch-map", wheel(-40.), cx);
            assert!(map_top(window) < initial_top, "Inspector scrolled");
            assert_eq!(rendered_rows(window, total), rows, "map stayed put");
            rows
        })
        .expect("window update");

    // Let the first gesture's momentum hold expire so that the next wheel event is a new one.
    cx.executor().advance_clock(Duration::from_secs(1));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let resting_top = map_top(window);
        window.scroll("branch-map", wheel(240.), cx);
        let scrolled = rendered_rows(window, total);
        assert!(
            scrolled[0] < rows[0],
            "map scrolled: {rows:?} -> {scrolled:?}"
        );
        assert!(scrolled.len() <= 16);
        assert_eq!(map_top(window), resting_top, "Inspector stayed put");

        // Redrawing must not snap a scrolled map back to the leaf.
        window.render_frame(cx);
        assert_eq!(rendered_rows(window, total), scrolled);

        // A changed leaf brings the map to the new leaf.
        view.update(cx, |view, cx| {
            let first = view.state().cached_branch_map().0[0].message_id;
            let tree = view.state.active_tree.as_mut().expect("tree");
            tree.conversation_mut().active_leaf = Some(first);
            view.state.rebuild_active_path_cache();
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(rendered_rows(window, total).first(), Some(&0));
    })
    .expect("window update");
}
