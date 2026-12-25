use super::*;

pub(super) fn mod_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-{key}")
    }
}

pub(super) fn mount_window(
    cx: &mut TestAppContext,
    state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    mount_window_with_size(cx, state, size(px(1440.), px(900.)))
}

pub(super) fn mount_window_with_size(
    cx: &mut TestAppContext,
    mut state: shale_ui::ShaleUiState,
    window_size: gpui_kit::Size<gpui_kit::Pixels>,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    // Nothing can be chosen or sent before. Tests of the start use `mount_loading_window`.
    mark_everything_loaded(&mut state);
    mount_state(cx, state, window_size)
}

/// Acts as if the stored providers, presets and preferences had arrived.
pub(super) fn mark_everything_loaded(state: &mut shale_ui::ShaleUiState) {
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = true;
}

/// Opens a window that has received nothing from the engine yet.
pub(super) fn mount_loading_window(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    let state = shale_ui::ShaleUiState::default();
    mount_state(cx, state, size(px(1440.), px(900.)))
}

pub(super) fn mount_state(
    cx: &mut TestAppContext,
    state: shale_ui::ShaleUiState,
    window_size: gpui_kit::Size<gpui_kit::Pixels>,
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
    let handle = cx.open_window(window_size, |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");
    (handle, view, captured)
}

pub(super) fn pending_approval_state(arguments: serde_json::Value) -> shale_ui::ShaleUiState {
    pending_approval_named("shell", "run_command", arguments)
}

pub(super) fn pending_approval_named(
    server_id: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Tool approval");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut msg = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Waiting for approval before running the tool.",
        MessageStatus::Streaming,
    );
    msg.tool_calls = vec![ToolCallRecord::pending(server_id, tool_name, arguments)];
    tree.insert_message(msg).expect("insert tool message");
    state.active_tree = Some(tree);
    state
}

pub(super) fn approval_args_label(window: &mut gpui_kit::Window) -> String {
    window
        .find("mcp-json-args")
        .label()
        .expect("approval arguments are exposed to the accessibility tree")
        .to_string()
}

pub(super) fn assert_in_horizontal_bounds(
    window: &gpui_kit::Window,
    id: impl Into<gpui_kit::ElementId>,
    pane_left: f32,
    pane_right: f32,
    context: &str,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    let elem_id = id.into();
    let bounds = window.find(elem_id.clone()).bounds();
    let left: f32 = bounds.left().into();
    let right: f32 = bounds.right().into();
    let width: f32 = bounds.size.width.into();
    let height: f32 = bounds.size.height.into();
    assert!(
        width > 0.0 && height > 0.0,
        "{context}: element {elem_id:?} must have non-zero size (got {width}x{height})"
    );
    assert!(
        left >= pane_left - 0.5 && right <= pane_right + 0.5,
        "{context}: element {elem_id:?} horizontal bounds [{left:.1}, {right:.1}] extend outside Settings pane [{pane_left:.1}, {pane_right:.1}]"
    );
    bounds
}

pub(super) fn scroll_settings_until_visible(
    window: &mut gpui_kit::Window,
    id: impl Into<gpui_kit::ElementId>,
    cx: &mut gpui_kit::App,
) {
    let elem_id = id.into();
    for _ in 0..16 {
        let snap = window.find(elem_id.clone());
        let pane = window.find("settings-content-pane").bounds();
        // An element cut off at the edge counts as visible, but a click goes to its center.
        let center = snap.bounds().center();
        if snap.visible() && pane.contains(&center) {
            return;
        }
        let dy = if center.y >= pane.bottom() {
            px(-180.)
        } else {
            px(180.)
        };
        window.scroll(
            "settings-content-pane",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), dy)),
            cx,
        );
    }
    assert!(
        window.find(elem_id.clone()).visible(),
        "element {elem_id:?} remained outside the visible viewport after scrolling settings-content-pane"
    );
}

/// Presses Tab until the element `id` has keyboard focus, failing if it is not in the tab order.
pub(super) fn tab_to(id: &'static str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    const MAX_TAB_PRESSES: usize = 200;
    for _ in 0..MAX_TAB_PRESSES {
        window.press("tab", cx);
        if window.try_find(id).and_then(|node| node.focused()) == Some(true) {
            return;
        }
    }
    panic!("`{id}` was not reached after {MAX_TAB_PRESSES} Tab presses");
}

/// Focuses the control `id` through the Tab order, for a control that is focusable through
/// `.tab_index(..)` alone. The test support layer cannot see the focus handle GPUI creates for it,
/// so this learns the handle first: pressing the pointer focuses the control, and releasing it
/// elsewhere does not click. One step back and one forward then only returns to a real Tab stop.
pub(super) fn tab_to_implicit(
    id: impl Into<gpui_kit::ElementId>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    let id = id.into();
    window.render_frame(cx);
    let center = window.find(id.clone()).bounds().center();
    window.drag(center, point(px(1.), px(1.)), cx);
    let control = window.focused(cx).expect("a pressed control takes focus");
    window.press("shift-tab", cx);
    assert!(!control.is_focused(window));
    window.press("tab", cx);
    assert!(
        control.is_focused(window),
        "`{id:?}` is not in the Tab order"
    );
}
