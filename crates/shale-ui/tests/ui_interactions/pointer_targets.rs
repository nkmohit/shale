//! Pointer target size (WCAG 2.2, 2.5.8) and visibility of focused, hover-revealed actions.

use super::helpers::*;
use super::*;

use gpui_kit::base::test_support::snapshots;
use gpui_kit::test::ElementSnapshot;
use gpui_kit::{Bounds, Pixels, Role as AccessibleRole, Window};
use shale_ui::ShaleUiState;

/// Minimum target width, height and center-to-center spacing in pixels.
const MIN_TARGET: f32 = 24.0;
/// Tolerance for rounding to device pixels.
const EPSILON: f32 = 0.05;

fn width(bounds: &Bounds<Pixels>) -> f32 {
    bounds.size.width.into()
}

fn height(bounds: &Bounds<Pixels>) -> f32 {
    bounds.size.height.into()
}

fn center_distance(a: &Bounds<Pixels>, b: &Bounds<Pixels>) -> f32 {
    let (a, b) = (a.center(), b.center());
    f32::from(a.x - b.x).hypot(f32::from(a.y - b.y))
}

fn is_full_size(bounds: &Bounds<Pixels>) -> bool {
    width(bounds) >= MIN_TARGET - EPSILON && height(bounds) >= MIN_TARGET - EPSILON
}

/// Distance from the center of `target` to the nearest point of `other`; 0 when nested.
fn center_to_edge(target: &Bounds<Pixels>, other: &Bounds<Pixels>) -> f32 {
    let center = target.center();
    let dx = f32::from(other.left() - center.x)
        .max(f32::from(center.x - other.right()))
        .max(0.0);
    let dy = f32::from(other.top() - center.y)
        .max(f32::from(center.y - other.bottom()))
        .max(0.0);
    dx.hypot(dy)
}

/// The 2.5.8 spacing exception: a 24px circle centered on an undersized target must not touch
/// another target, or the same circle of another undersized target.
fn has_required_spacing(target: &Bounds<Pixels>, other: &Bounds<Pixels>) -> bool {
    center_to_edge(target, other) >= MIN_TARGET / 2.0 - EPSILON
        && (is_full_size(other) || center_distance(target, other) >= MIN_TARGET - EPSILON)
}

fn element_name(snapshot: &ElementSnapshot) -> String {
    snapshot
        .path()
        .last()
        .map(|id| id.to_string())
        .unwrap_or_default()
}

/// Whether a rendered element reacts to clicks. GPUI does not expose click listeners, so this
/// goes by accessible role, and by focusability for Shale's own clickable rows and pills, which
/// have no role. Panes and other large focus scopes are not click targets.
fn is_click_target(snapshot: &ElementSnapshot) -> bool {
    let by_role = matches!(
        snapshot.role(),
        Some(
            AccessibleRole::Button
                | AccessibleRole::Switch
                | AccessibleRole::CheckBox
                | AccessibleRole::RadioButton
                | AccessibleRole::Link
                | AccessibleRole::Tab
                | AccessibleRole::MenuItem
        )
    );
    let name = element_name(snapshot);
    let focusable_control = snapshot.role().is_none()
        && matches!(snapshot.try_focused(), Ok(Some(_)))
        && height(&snapshot.bounds()) <= 60.0
        // Text fields: clicking one places the caret.
        && !name.contains("input")
        && !name.contains("search");
    // The name inside a chip has a tooltip, but the click goes to the chip.
    let is_chip = name.starts_with("composer-att-") && !name.starts_with("composer-att-name-");
    by_role || focusable_control || is_chip
}

fn undersized_targets(surface: &str, window: &Window) -> Vec<String> {
    let viewport = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
    let targets: Vec<(String, Bounds<Pixels>)> = snapshots(window)
        .iter()
        .filter(|snapshot| is_click_target(snapshot))
        .map(|snapshot| (element_name(snapshot), snapshot.bounds()))
        .filter(|(_, bounds)| !bounds.is_empty() && viewport.contains(&bounds.center()))
        .collect();
    assert!(
        targets.len() > 5,
        "{surface}: too few targets were rendered"
    );

    let mut failures = Vec::new();
    for (index, (name, bounds)) in targets.iter().enumerate() {
        if is_full_size(bounds) {
            continue;
        }
        for (other_index, (other_name, other)) in targets.iter().enumerate() {
            if index != other_index && !has_required_spacing(bounds, other) {
                failures.push(format!(
                    "{surface}: {name} is {:.1}x{:.1} and too close to {other_name}",
                    width(bounds),
                    height(bounds)
                ));
            }
        }
    }
    failures
}

/// A chat whose artifact has two revisions, opened as a diff so version and hunk steppers show.
fn artifact_diff_state() -> Box<ShaleUiState> {
    let mut tree = ConversationTree::new(Conversation::new("Artifact diff"));
    let conversation_id = tree.conversation().id;
    let mut parent = None;
    for revision in 1..=2 {
        parent = Some(
            tree.insert_message(Message::assistant(
                conversation_id,
                parent,
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                format!("```rust:src/main.rs\nfn main() {{\n    step({revision});\n}}\n```"),
                MessageStatus::Complete,
            ))
            .expect("insert revision"),
        );
    }
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    state.artifact_pane.open = true;
    state.artifact_pane.selected_version_idx = 1;
    state.artifact_pane.view_mode = shale_ui::ArtifactViewMode::UnifiedDiff;
    Box::new(state)
}

/// The demo chat with one UI state changed. Boxed, because a dozen of them do not fit on the stack
/// of a test thread.
fn demo_state_with(change: impl FnOnce(&mut ShaleUiState)) -> Box<ShaleUiState> {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    change(&mut state);
    Box::new(state)
}

#[gpui_kit::test]
fn every_click_target_is_24px_or_meets_the_spacing_exception(cx: &mut TestAppContext) {
    // Each surface names a control that proves the surface was really rendered.
    let mut surfaces: Vec<(String, &str, Box<ShaleUiState>)> = [
        (
            "chat",
            "inspector-knowledge-remove-0",
            demo_state_with(|_| {}),
        ),
        (
            "compact chat",
            "sidebar-folder-delete-0",
            demo_state_with(|state| state.compact_density = true),
        ),
        (
            "collapsed sidebar",
            "rail-settings",
            demo_state_with(|state| state.sidebar_collapsed = true),
        ),
        (
            "find bar",
            "in-chat-find-close",
            demo_state_with(|state| state.in_chat_find_open = true),
        ),
        (
            "new folder",
            "sidebar-create-folder-cancel",
            demo_state_with(|state| state.creating_folder = true),
        ),
        (
            "rename folder",
            "sidebar-folder-rename-confirm",
            demo_state_with(|state| state.renaming_folder_id = state.folders.first().map(|f| f.id)),
        ),
        (
            "rename chat",
            "sidebar-rename-cancel",
            demo_state_with(|state| {
                state.renaming_conversation_id = state.conversations.first().map(|c| c.id);
            }),
        ),
        (
            "attachment preview",
            "composer-att-preview-close",
            demo_state_with(|state| {
                state.preview_attachment_id = state.composer_attachments.first().map(|a| a.id);
            }),
        ),
        ("artifact diff", "artifact-hunk-next", artifact_diff_state()),
        (
            "arena",
            "arena-remove-col-0",
            demo_state_with(|state| state.mode = AppMode::Arena),
        ),
    ]
    .into_iter()
    .map(|(name, marker, state)| (name.to_owned(), marker, state))
    .collect();
    for tab in SettingsTab::ALL {
        surfaces.push((
            format!("{tab:?} settings"),
            "titlebar-settings",
            demo_state_with(|state| {
                state.mode = AppMode::Settings;
                state.settings_tab = *tab;
            }),
        ));
    }

    let mut failures = Vec::new();
    for (surface, marker, state) in surfaces {
        let (handle, _, _) = mount_window(cx, *state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find(marker).is_some(),
                "{surface}: {marker} was not rendered"
            );
            failures.extend(undersized_targets(&surface, window));
        })
        .unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[gpui_kit::test]
fn secret_visibility_toggle_reveals_and_hides_the_field(cx: &mut TestAppContext) {
    let state = demo_state_with(|state| {
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Providers;
    });
    let (handle, _, _) = mount_window(cx, *state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let mut field = window.within("provider-key-Anthropic");
        assert!(is_full_size(
            &field.find("toggle-secret-visibility").bounds()
        ));
        for label in ["Show secret", "Hide secret", "Show secret"] {
            assert_eq!(field.find("toggle-secret-visibility").label(), Some(label));
            field.click("toggle-secret-visibility", cx);
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn icon_actions_named_in_issue_499_have_separate_24px_targets(cx: &mut TestAppContext) {
    let state = demo_state_with(|state| {
        state.preview_attachment_id = state.composer_attachments.first().map(|a| a.id);
    });
    let (handle, view, _) = mount_window(cx, *state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        for id in [
            "remove-att-0",
            "composer-att-preview-close",
            "inspector-knowledge-reindex-0",
            "inspector-knowledge-remove-0",
            "sidebar-thread-menu-0",
            "sidebar-folder-rename-0",
            "sidebar-folder-delete-0",
        ] {
            let bounds = window.find(id).bounds();
            assert!(
                is_full_size(&bounds),
                "{id} is {}x{}, expected at least 24x24",
                width(&bounds),
                height(&bounds)
            );
        }
        for (destructive, neighbor) in [
            (
                "inspector-knowledge-remove-0",
                "inspector-knowledge-reindex-0",
            ),
            ("sidebar-folder-delete-0", "sidebar-folder-rename-0"),
        ] {
            let destructive_bounds = window.find(destructive).bounds();
            let neighbor_bounds = window.find(neighbor).bounds();
            assert!(
                center_distance(&destructive_bounds, &neighbor_bounds) >= MIN_TARGET,
                "{destructive} is too close to {neighbor}"
            );
            assert!(
                !destructive_bounds.intersects(&neighbor_bounds),
                "{destructive} overlaps {neighbor}"
            );
        }

        let close = window.find("composer-att-preview-close");
        assert_eq!(close.role(), Some(AccessibleRole::Button));
        assert_eq!(close.label(), Some("Close attachment preview"));
        assert_eq!(close.focused(), Some(false));
        window.click("composer-att-preview-close", cx);
        assert_eq!(view.read(cx).state().preview_attachment_id, None);

        // A click on the very corner of the remove target must not fall through to the chip.
        window.click_at("remove-att-0", point(px(1.), px(1.)), cx);
        assert!(view.read(cx).state().composer_attachments.is_empty());
        assert_eq!(view.read(cx).state().preview_attachment_id, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn user_message_actions_are_visible_while_one_has_keyboard_focus(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        view.read(cx).focus_handle(cx).focus(window, cx);
        window.render_frame(cx);
        let group = snapshots(window)
            .iter()
            .map(element_name)
            .find(|name| name.starts_with("user-header-actions-"))
            .expect("a user message is on screen");
        let group = gpui_kit::SharedString::from(group);
        assert!(
            !window.find(group.clone()).visible(),
            "actions stay hidden without hover or focus"
        );

        let mut focused_actions = Vec::new();
        for _ in 0..200 {
            window.press("tab", cx);
            let focused = snapshots(window)
                .iter()
                .filter(|snapshot| {
                    snapshot.path().iter().any(|id| id.to_string() == *group)
                        && matches!(snapshot.try_focused(), Ok(Some(true)))
                })
                .map(element_name)
                .next();
            assert_eq!(
                window.find(group.clone()).visible(),
                focused.is_some(),
                "the action group is painted exactly while one of its buttons has focus"
            );
            if let Some(name) = focused
                && !focused_actions.contains(&name)
            {
                focused_actions.push(name);
            }
            if focused_actions.len() == 2 {
                break;
            }
        }
        assert_eq!(focused_actions.len(), 2, "Tab reaches Copy and Edit");
    })
    .unwrap();
}

/// Tabs to a control that is only a few stops away from the current focus.
fn tab_to_nearby(id: &'static str, window: &mut Window, cx: &mut gpui_kit::App) {
    for _ in 0..5 {
        window.press("tab", cx);
        if window.find(id).focused() == Some(true) {
            return;
        }
    }
    panic!("Tab does not reach {id}");
}

/// Whether the second attachment chip itself has focus. A chip also reports focus while its nested
/// remove button has it.
fn second_chip_has_focus(window: &Window) -> bool {
    window.find("composer-att-1").focused() == Some(true)
        && window.find("remove-att-1").focused() == Some(false)
}

#[gpui_kit::test]
fn closing_the_attachment_preview_from_the_keyboard_returns_focus_to_its_attachment(
    cx: &mut TestAppContext,
) {
    // Two attachments, so focus on the first chip or on the composer would not pass.
    let state = demo_state_with(|state| {
        let mut second = state.composer_attachments[0].clone();
        second.id = shale_core::AttachmentId::new();
        state.composer_attachments.push(second);
    });
    let (handle, view, _) = mount_window(cx, *state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let second_id = view.read(cx).state().composer_attachments[1].id;
        window.click("composer-att-1", cx);
        assert_eq!(view.read(cx).state().preview_attachment_id, Some(second_id));

        tab_to_nearby("composer-att-preview-close", window, cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().preview_attachment_id, None);
        assert!(
            second_chip_has_focus(window),
            "the close button returns focus to the attachment"
        );

        window.press("enter", cx);
        assert_eq!(
            view.read(cx).state().preview_attachment_id,
            Some(second_id),
            "Enter on the chip opens its preview"
        );
        tab_to_nearby("composer-att-preview-close", window, cx);
        assert!(
            (0..5).any(|_| {
                window.press("shift-tab", cx);
                second_chip_has_focus(window)
            }),
            "the chip is a tab stop"
        );
        tab_to_nearby("composer-att-preview-close", window, cx);
        window.press("escape", cx);
        assert_eq!(view.read(cx).state().preview_attachment_id, None);
        assert!(
            second_chip_has_focus(window),
            "Escape returns focus to the attachment"
        );
    })
    .unwrap();
}
