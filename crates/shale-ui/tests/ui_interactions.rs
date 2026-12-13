//! Headless GPUI interaction and virtualization tests for `shale-ui`.

extern crate gpui_kit as gpui;

use std::sync::{Arc, Mutex};

use gpui_kit::base::Root;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, px, size};
use shale_core::{AppCommand, ToolApprovalState};
use shale_ui::{
    AppMode, CommandCallback, ShaleRootView, apply_zed_theme_json, benchmark_10k_state,
    demo_showcase_state, register_keybindings,
};

fn mount_window(
    cx: &mut TestAppContext,
    state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });

    let mut content = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");
    (handle, view, captured)
}

#[gpui_kit::test]
fn mode_switching_cycles_all_workspace_modes(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(window.try_find("shale-thread-pane").is_some());

        window.click("mode-arena", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-arena-view").is_some());

        window.click("mode-quick-ask", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::QuickAsk);
        assert!(window.try_find("shale-quick-ask-card").is_some());

        window.click("mode-settings", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert!(window.try_find("shale-settings-view").is_some());

        window.click("mode-chat", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_and_inspector_collapse_and_expand(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());
        assert!(window.try_find("shale-inspector").is_some());

        window.click("toggle-sidebar", cx);
        assert!(view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar-collapsed").is_some());

        window.click("toggle-sidebar", cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());

        window.click("toggle-inspector", cx);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_none());

        window.click("toggle-inspector", cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn branch_switcher_emits_command_and_updates_active_path(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        // Scroll row 1 so its bottom action bar (branch switcher) is clearly inside the viewport.
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        // Active showcase thread sits on branch 2/3 (4 messages deep).
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        window.click("branch-prev", cx);
        // Branch 1/3 is a 2-message leaf (u1 -> a1_alt1).
        assert_eq!(view.read(cx).state().active_message_count(), 2);
        assert_eq!(window.find("branch-counter").label(), Some("1/3"));

        window.click("branch-next", cx);
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));
    })
    .unwrap();

    let recorded = commands.lock().unwrap();
    let switch_cmds: Vec<isize> = recorded
        .iter()
        .filter_map(|cmd| match cmd {
            AppCommand::SwitchBranch { delta, .. } => Some(*delta),
            _ => None,
        })
        .collect();
    assert_eq!(switch_cmds, vec![-1, 1]);
}

#[gpui_kit::test]
fn mcp_approve_and_deny_emit_typed_commands(cx: &mut TestAppContext) {
    // Test Approve path
    let (handle_a, view_a, commands_a) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle_a.into(), |_, window, cx| {
        // Scroll to the bottom so the last message containing the pending MCP card is in view.
        let scroller = view_a.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.click("mcp-approve-btn", cx);

        let last_msg = view_a
            .read(cx)
            .state()
            .active_messages()
            .last()
            .copied()
            .expect("last message");
        assert!(
            last_msg
                .tool_calls
                .iter()
                .all(|tc| tc.approval == ToolApprovalState::Approved)
        );
    })
    .unwrap();
    assert!(
        commands_a
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::ApproveToolCall { .. }))
    );

    // Test Deny path on a fresh showcase window
    let (handle_d, view_d, commands_d) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle_d.into(), |_, window, cx| {
        let scroller = view_d.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.click("mcp-deny-btn", cx);

        let last_msg = view_d
            .read(cx)
            .state()
            .active_messages()
            .last()
            .copied()
            .expect("last message");
        assert!(
            last_msg
                .tool_calls
                .iter()
                .any(|tc| matches!(tc.approval, ToolApprovalState::Denied { .. }))
        );
    })
    .unwrap();
    assert!(
        commands_d
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::DenyToolCall { .. }))
    );
}

#[gpui_kit::test]
fn theme_toggle_and_live_zed_theme_json_import(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(cx.theme().is_dark());
        let dark_bg = cx.theme().background;

        window.click("toggle-theme", cx);
        assert!(!cx.theme().is_dark());
        assert!(!view.read(cx).state().is_dark);
        assert_ne!(cx.theme().background, dark_bg);

        window.click("toggle-theme", cx);
        assert!(cx.theme().is_dark());

        // Live-apply a Zed theme JSON document
        let zed_json = r##"{
            "name": "Nord Test",
            "themes": [{
                "name": "Nord Polar",
                "appearance": "dark",
                "style": {
                    "background": "#2e3440ff",
                    "surface.background": "#3b4252ff",
                    "text": "#eceff4ff",
                    "text.muted": "#d8dee9ff",
                    "border": "#4c566aff",
                    "text.accent": "#88c0d0ff"
                }
            }]
        }"##;
        let imported = apply_zed_theme_json(zed_json, cx).expect("parse Zed theme");
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Nord Polar");
        assert_ne!(cx.theme().background, dark_bg);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn virtualized_10000_variable_height_messages_mount_and_scroll(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        // Jump to middle of the 10,000-message transcript
        let scrolled_mid = scroller.update(cx, |s, cx| s.scroll_to_item(5_000, cx));
        assert!(scrolled_mid);
        window.render_frame(cx);
        assert_eq!(scroller.read(cx).logical_scroll_top().item_ix, 5_000);

        // Jump to the live tail at message 9,999
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        assert!(scroller.read(cx).is_following_tail());
    })
    .unwrap();
}
