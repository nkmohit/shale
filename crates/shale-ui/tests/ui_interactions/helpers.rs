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
        MessageStatus::Complete,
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
