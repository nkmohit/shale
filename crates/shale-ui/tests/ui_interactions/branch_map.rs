//! Inspector branch map: complete at every conversation size, windowed around the active leaf.

use std::time::Duration;

use gpui_kit::component::Theme;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ScrollDelta, TestAppContext, Window, point, px, size};
use shale_core::{
    AppCommand, Conversation, ConversationTree, CoreEvent, DEFAULT_MODEL_ID, Message, MessageId,
    MessageStatus, ProviderKind,
};

use super::helpers::{mount_window, mount_window_with_size};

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

            // The Inspector tab bar pushes the branch map's center below the 900px viewport,
            // so scroll partway down to hit-test the map center while leaving scroll room below.
            let bounds = window.find("branch-map").bounds();
            let viewport_h = window.viewport_size().height;
            let scroll_down = (bounds.center().y - (viewport_h - px(60.))).max(px(0.));
            if scroll_down > px(0.) {
                window.scroll("shale-inspector", wheel(-f32::from(scroll_down)), cx);
            }
            rows
        })
        .expect("window update");

    // Let the Inspector pre-scroll gesture expire so the next wheel event belongs to the map.
    cx.executor().advance_clock(Duration::from_secs(1));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The map rests at its bottom end, so wheeling down is handed to the Inspector.
        let initial_top = map_top(window);
        window.scroll("branch-map", wheel(-40.), cx);
        assert!(map_top(window) < initial_top, "Inspector scrolled");
        assert_eq!(rendered_rows(window, total), rows, "map stayed put");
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

#[gpui_kit::test]
fn branch_map_tag_click_switches_branch_beside_the_scrollbar(cx: &mut TestAppContext) {
    let (tree, original, _) = chat_with_edited_turn(30, 10);
    let total = tree.len();
    let mut state = state_with(tree);
    // The smallest window hides the Inspector unless the user opened it there.
    state.inspector_user_pinned_open = true;
    let original_row = row_of(&state, original);
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    // Platforms show scrollbars at different moments. A permanent one is the strictest case.
    cx.update(|cx| Theme::set_scrollbar_mode(ScrollbarMode::Always, cx));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.scroll(
            "shale-inspector",
            ScrollDelta::Pixels(point(px(0.), px(-5_000.))),
            cx,
        );
    })
    .expect("window update");
    // Let the Inspector gesture expire so that the next wheel event belongs to the map.
    cx.executor().advance_clock(Duration::from_secs(1));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Rows are 24 px apart. Leave the older fork a few rows below the top of the map.
        let first_row = rendered_rows(window, total)[0];
        let rows_up = (first_row + 6 - original_row) as f32;
        window.scroll(
            "branch-map",
            ScrollDelta::Pixels(point(px(0.), px(rows_up * 24.))),
            cx,
        );

        let map = window.find("branch-map").bounds();
        let tag = window.find(("branch-map-tag", original_row)).bounds();
        assert!(
            tag.right() <= map.right() - Scrollbar::width(),
            "tag {tag:?} must end before the scrollbar track of {map:?}"
        );

        window.click(("branch-map-tag", original_row), cx);
        let path = view.read(cx).state().active_tree.as_ref().expect("tree");
        assert!(
            path.current_active_path()
                .iter()
                .any(|message| message.id == original),
            "clicking the tag switches to its branch"
        );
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

#[gpui_kit::test]
fn branch_map_follows_a_leaf_that_arrives_before_its_tree(cx: &mut TestAppContext) {
    // The map rests at its top, on the first message.
    let (mut tree, original, edited) = chat_with_edited_turn(100, 0);
    tree.conversation_mut().active_leaf = Some(original);
    // The engine's tree after another Edit & Branch: its new leaf is the last row.
    let mut updated = tree.clone();
    let new_leaf = updated
        .edit_and_branch(edited, "edited again".into(), Vec::new())
        .expect("edit question");
    let total = updated.len();
    let (handle, view, _) = mount_window(cx, state_with(tree));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(rendered_rows(window, total).first(), Some(&0));

        // A frame is drawn between the two events of the engine.
        view.update(cx, |view, cx| {
            let conversation = updated.conversation().clone();
            view.apply_core_event(CoreEvent::ConversationUpdated { conversation }, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().branch_map_active_leaf_row(), None);

        view.update(cx, |view, cx| {
            let tree = Box::new(updated);
            view.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
        });
        window.render_frame(cx);
        let leaf_row = row_of(view.read(cx).state(), new_leaf);
        assert_eq!(leaf_row, total - 1);
        assert!(
            rendered_rows(window, total).contains(&leaf_row),
            "the map scrolls to the new leaf once its tree is loaded"
        );
    })
    .expect("window update");
}
