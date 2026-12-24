//! MCP elicitation card: attribution, answers, links that never open alone, and
//! presses that must not answer a question nobody has read.

use super::helpers::*;
use super::*;
use gpui_kit::{
    KeyDownEvent, KeyUpEvent, Keystroke, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput,
    ScrollDelta, Window,
};
use shale_core::{
    ConversationId, ElicitationField, ElicitationFieldKind, ElicitationId, ElicitationKind,
    ElicitationOption, ElicitationRequest, ElicitationResponse, ElicitationUrlWarning,
};

fn request(message: &str, kind: ElicitationKind) -> ElicitationRequest {
    ElicitationRequest {
        id: ElicitationId::new(),
        server_id: "files".into(),
        server_name: "Team Files".into(),
        tool_name: Some("move_file".into()),
        conversation_id: Some(ConversationId::new()),
        message: message.into(),
        kind,
    }
}

fn field(name: &str, required: bool, kind: ElicitationFieldKind) -> ElicitationField {
    ElicitationField {
        name: name.into(),
        title: None,
        description: None,
        required,
        default: None,
        kind,
    }
}

fn text() -> ElicitationFieldKind {
    ElicitationFieldKind::Text {
        min_length: None,
        max_length: None,
        pattern: None,
        format: None,
    }
}

fn options(values: &[&str]) -> Vec<ElicitationOption> {
    values
        .iter()
        .map(|value| ElicitationOption {
            value: (*value).into(),
            title: (*value).into(),
        })
        .collect()
}

fn link() -> ElicitationKind {
    ElicitationKind::Url {
        url: "https://xn--pple-43d.com/connect?state=abc123".into(),
        host: "xn--pple-43d.com".into(),
        warnings: vec![ElicitationUrlWarning::Punycode],
    }
}

type Commands = Arc<Mutex<Vec<AppCommand>>>;

fn answers(commands: &Commands) -> Vec<(ElicitationId, ElicitationResponse)> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            AppCommand::RespondToElicitation {
                elicitation_id,
                response,
            } => Some((*elicitation_id, response.clone())),
            _ => None,
        })
        .collect()
}

/// Id of a part of the card for `request`.
fn part(name: &str, request: ElicitationId) -> gpui_kit::SharedString {
    format!("elicitation-{name}-{request}").into()
}

/// Id of a field, option or message inside the card for `request`.
fn row(name: &str, request: ElicitationId, index: &str) -> gpui_kit::SharedString {
    format!("elicitation-{name}-{request}-{index}").into()
}

/// Lets the card be on screen long enough to take an answer.
fn settle(cx: &mut TestAppContext, handle: WindowHandle<Root>) {
    cx.run_until_parked();
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    draw(cx, handle);
}

fn draw(cx: &mut TestAppContext, handle: WindowHandle<Root>) {
    cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

fn show(
    cx: &mut TestAppContext,
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    requests: Vec<ElicitationRequest>,
) {
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(CoreEvent::McpElicitationsUpdated { requests }, window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
}

fn confirm(message: &str) -> ElicitationRequest {
    request(message, ElicitationKind::Form { fields: Vec::new() })
}

fn scroll_to(window: &mut Window, id: gpui_kit::SharedString, y: f32, cx: &mut gpui_kit::App) {
    window.scroll(id, ScrollDelta::Pixels(point(px(0.), px(y))), cx);
}

fn mount(
    cx: &mut TestAppContext,
    requests: Vec<ElicitationRequest>,
) -> (WindowHandle<Root>, Entity<ShaleRootView>, Commands) {
    let mounted = mount_unsettled(cx, requests);
    settle(cx, mounted.0);
    mounted
}

fn mount_unsettled(
    cx: &mut TestAppContext,
    requests: Vec<ElicitationRequest>,
) -> (WindowHandle<Root>, Entity<ShaleRootView>, Commands) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(CoreEvent::McpElicitationsUpdated { requests }, window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    (handle, view, commands)
}

#[gpui_kit::test]
fn form_names_the_server_validates_and_submits_typed_answers(cx: &mut TestAppContext) {
    let mut size = field(
        "size",
        false,
        ElicitationFieldKind::Number {
            integer: true,
            minimum: Some(1.0),
            maximum: Some(5.0),
        },
    );
    size.default = Some(json!(3));
    let form = request(
        "Pick a \"target\"\u{202E}",
        ElicitationKind::Form {
            fields: vec![
                field("folder", true, text()),
                field(
                    "mode",
                    true,
                    ElicitationFieldKind::Choice {
                        options: options(&["copy", "move"]),
                    },
                ),
                field("overwrite", false, ElicitationFieldKind::Boolean),
                field(
                    "tags",
                    false,
                    ElicitationFieldKind::MultiChoice {
                        options: options(&["a", "b", "c"]),
                        min_items: None,
                        max_items: None,
                    },
                ),
                size,
            ],
        },
    );
    let id = form.id;
    let (handle, _, commands) = mount(cx, vec![form]);
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(
            window.find(part("card", id)).label(),
            Some("Team Files is asking for input")
        );
        assert_eq!(
            window.find(part("origin", id)).label(),
            Some("MCP server files")
        );
        assert_eq!(
            window.find(part("tool", id)).label(),
            Some("Tool, as the server names it: \"move_file\"")
        );
        assert_eq!(
            window.find(part("attribution", id)).label(),
            Some("Message from Team Files:")
        );
        assert_eq!(
            window.find(part("message", id)).label(),
            Some("Pick a \"target\"⟨U+202E⟩")
        );
        assert!(window.find(part("secrets-warning", id)).visible());

        // Fields that were filled in or left out must not be sent unseen.
        assert!(window.try_find(part("hint", id)).is_some());
        window.click(part("accept", id), cx);
        assert!(window.try_find(row("error", id, "0")).is_none());
        scroll_to(window, part("body", id), -2_000., cx);
    })
    .unwrap();
    draw(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        // Missing answers are explained and nothing is sent.
        window.click(part("accept", id), cx);
        window.render_frame(cx);
        let error = window.find(row("error", id, "0"));
        assert_eq!(error.label(), Some("folder: This field is required."));
        assert!(window.try_find(row("error", id, "1")).is_some());
        assert_eq!(
            window.find(part("hint", id)).label(),
            Some("Check the marked fields.")
        );
        assert!(answers(&commands).is_empty());

        scroll_to(window, part("body", id), 2_000., cx);
        window.click(row("input", id, "0"), cx);
        window.input("reports", cx);
        for option in ["1-0", "1-1"] {
            window.render_frame(cx);
            window.click(row("option", id, option), cx);
        }
        // The rest of the form is below the fold.
        scroll_to(window, part("body", id), -2_000., cx);
        window.render_frame(cx);
        window.click(row("check", id, "2"), cx);
        window.render_frame(cx);
        window.click(row("option", id, "3-2"), cx);
        window.render_frame(cx);
        window.click(part("accept", id), cx);
        window.render_frame(cx);
        assert!(window.try_find(part("card", id)).is_none());
    })
    .unwrap();
    let ElicitationResponse::Accept { content } = answers(&commands)
        .into_iter()
        .find(|(answered, _)| *answered == id)
        .expect("one answer")
        .1
    else {
        panic!("expected an accepted form");
    };
    assert_eq!(
        serde_json::to_value(content).unwrap(),
        json!({
            "folder": "reports",
            "mode": "move",
            "overwrite": true,
            "tags": ["c"],
            "size": 3
        })
    );
}

#[gpui_kit::test]
fn links_show_the_whole_address_and_open_only_on_click(cx: &mut TestAppContext) {
    let first = request("Sign in", link());
    let id = first.id;
    let (handle, _, commands) = mount(cx, vec![first]);
    assert_eq!(cx.opened_url(), None, "showing a request must not open it");
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(
            window.find(part("url", id)).label(),
            Some("Full address: https://xn--pple-43d.com/connect?state=abc123")
        );
        assert_eq!(
            window.find(part("host", id)).label(),
            Some("Site: xn--pple-43d.com")
        );
        window.click(part("open", id), cx);
    })
    .unwrap();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://xn--pple-43d.com/connect?state=abc123")
    );
    assert_eq!(
        answers(&commands),
        [(id, ElicitationResponse::accept_empty())]
    );
}

#[gpui_kit::test]
fn decline_and_cancel_answer_without_opening_anything(cx: &mut TestAppContext) {
    let (first, second) = (request("One", link()), request("Two", link()));
    let ids = [first.id, second.id];
    let (handle, _, commands) = mount(cx, vec![first, second]);
    cx.update_window(handle.into(), |_, window, cx| {
        let origin = window.find(part("origin", ids[0]));
        assert!(origin.label().unwrap().ends_with("1 more waiting"));
        window.click(part("decline", ids[0]), cx);
    })
    .unwrap();
    draw(cx, handle);
    settle(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        window.click(part("cancel", ids[1]), cx);
        window.render_frame(cx);
        assert!(window.try_find(part("card", ids[1])).is_none());
    })
    .unwrap();
    assert_eq!(cx.opened_url(), None);
    assert_eq!(
        answers(&commands),
        [
            (ids[0], ElicitationResponse::Decline),
            (ids[1], ElicitationResponse::Cancel)
        ]
    );
}

#[gpui_kit::test]
fn card_follows_the_engine_and_stays_visible_outside_chat(cx: &mut TestAppContext) {
    let (first, second) = (confirm("Continue?"), confirm("Really?"));
    let ids = [first.id, second.id];
    let (handle, view, commands) = mount(cx, vec![first, second]);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.state_mut().mode = AppMode::Settings;
            cx.notify();
        });
        window.render_frame(cx);
        window.click(part("accept", ids[0]), cx);
        assert_eq!(answers(&commands).len(), 1, "the card must be reachable");
        window.render_frame(cx);
        assert!(window.try_find(part("card", ids[1])).is_some());
    })
    .unwrap();
    // Withdrawn by the server, or its tool call ended.
    show(cx, handle, &view, Vec::new());
    cx.update_window(handle.into(), |_, window, _| {
        assert!(window.try_find(part("card", ids[1])).is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_double_click_answers_only_the_question_that_was_read(cx: &mut TestAppContext) {
    let (first, second) = (confirm("Continue?"), confirm("Delete all files?"));
    let ids = [first.id, second.id];
    let (handle, _, commands) = mount(cx, vec![first, second]);
    let accept = |id| (id, ElicitationResponse::accept_empty());
    cx.update_window(handle.into(), |_, window, cx| {
        let button = window.find(part("accept", ids[0])).bounds();
        window.double_click(part("accept", ids[0]), cx);
        window.render_frame(cx);
        assert_eq!(
            window.find(part("accept", ids[1])).bounds(),
            button,
            "the test needs the second button under the pointer"
        );
        // Declining by accident is not better.
        window.click(part("decline", ids[1]), cx);
    })
    .unwrap();
    assert_eq!(answers(&commands), [accept(ids[0])]);

    settle(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        window.click(part("accept", ids[1]), cx);
    })
    .unwrap();
    assert_eq!(answers(&commands), [accept(ids[0]), accept(ids[1])]);
}

fn mouse(window: &mut Window, id: gpui_kit::SharedString, down: bool, cx: &mut gpui_kit::App) {
    let position = window.find(id).bounds().center();
    let modifiers = window.modifiers();
    let event = if down {
        PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
            first_mouse: false,
        })
    } else {
        PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers,
            click_count: 1,
        })
    };
    window.dispatch_event(event, cx);
    window.render_frame(cx);
}

#[gpui_kit::test]
fn a_press_must_begin_and_end_on_the_same_ready_card(cx: &mut TestAppContext) {
    let (first, second) = (confirm("Continue?"), confirm("Delete all files?"));
    let ids = [first.id, second.id];
    let (handle, view, commands) = mount_unsettled(cx, vec![first]);

    // Pressed before the card was on screen long enough.
    cx.update_window(handle.into(), |_, window, cx| {
        window.hover(part("accept", ids[0]), cx);
        mouse(window, part("accept", ids[0]), true, cx);
    })
    .unwrap();
    settle(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        mouse(window, part("accept", ids[0]), false, cx);
        assert!(answers(&commands).is_empty());
        mouse(window, part("accept", ids[0]), true, cx);
    })
    .unwrap();

    // The server swaps the question while the button is held down.
    show(cx, handle, &view, vec![second]);
    settle(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        mouse(window, part("accept", ids[1]), false, cx);
    })
    .unwrap();
    assert!(answers(&commands).is_empty());
}

#[gpui_kit::test]
fn a_new_question_does_not_replace_the_one_being_read(cx: &mut TestAppContext) {
    let first = confirm("Continue?");
    let mut second = confirm("From the open chat");
    let (handle, view, _) = mount(cx, vec![first.clone()]);
    second.conversation_id = cx.update(|cx| {
        let tree = view.read(cx).state().active_tree.as_ref();
        Some(tree.expect("an open chat").conversation().id)
    });
    show(cx, handle, &view, vec![first.clone(), second.clone()]);
    cx.update_window(handle.into(), |_, window, _| {
        assert!(window.try_find(part("card", first.id)).is_some());
        assert!(window.try_find(part("card", second.id)).is_none());
    })
    .unwrap();
}

fn key(window: &mut Window, name: &str, down: bool, cx: &mut gpui_kit::App) {
    let keystroke = Keystroke::parse_with_os(name, cx.platform_info().os).unwrap();
    let event = if down {
        PlatformInput::KeyDown(KeyDownEvent {
            keystroke,
            is_held: false,
            prefer_character_input: false,
        })
    } else {
        PlatformInput::KeyUp(KeyUpEvent { keystroke })
    };
    window.dispatch_event(event, cx);
    window.render_frame(cx);
}

/// Presses or releases the shortcut modifier.
fn modifier(window: &mut Window, down: bool, cx: &mut gpui_kit::App) {
    let modifiers = if down {
        gpui_kit::Modifiers::secondary_key(cx)
    } else {
        gpui_kit::Modifiers::default()
    };
    let event = PlatformInput::ModifiersChanged(gpui_kit::ModifiersChangedEvent {
        modifiers,
        capslock: window.capslock(),
    });
    window.dispatch_event(event, cx);
    window.render_frame(cx);
}

#[gpui_kit::test]
fn a_held_shortcut_submits_one_form_and_never_the_composer(cx: &mut TestAppContext) {
    let form = |message| {
        let fields = vec![field("folder", false, text())];
        request(message, ElicitationKind::Form { fields })
    };
    let (first, second) = (form("First"), form("Second"));
    let ids = [first.id, second.id];
    let (handle, _, commands) = mount(cx, vec![first, second]);
    let send = mod_shortcut("enter");
    cx.update_window(handle.into(), |_, window, cx| {
        window.click(row("input", ids[0], "0"), cx);
        window.input("reports", cx);
        modifier(window, true, cx);
        key(window, &send, true, cx);
        key(window, &send, true, cx);
    })
    .unwrap();
    assert_eq!(answers(&commands).len(), 1);
    settle(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(
            window.find(part("card", ids[1])).focused(),
            Some(true),
            "the focus stays with the requests"
        );
        key(window, &send, true, cx);
        assert_eq!(answers(&commands).len(), 1, "a held key is not a new press");
        key(window, &send, false, cx);
        modifier(window, false, cx);
        modifier(window, true, cx);
        key(window, &send, true, cx);
    })
    .unwrap();
    let answered: Vec<_> = answers(&commands).into_iter().map(|(id, _)| id).collect();
    assert_eq!(answered, ids);
    assert!(!leaked(&commands), "the shortcut must stay on the card");
}

#[gpui_kit::test]
fn enter_and_space_need_a_press_that_began_on_the_card(cx: &mut TestAppContext) {
    for name in ["enter", "space"] {
        let (first, second) = (confirm("Continue?"), confirm("Delete all files?"));
        let ids = [first.id, second.id];
        let (handle, view, commands) = mount(cx, vec![first, second]);
        // Reach the first button of the card by keyboard.
        let focus_button = |window: &mut Window, id, cx: &mut gpui_kit::App| {
            for _ in 0..5 {
                if window.find(part("card", id)).focused() == Some(true) {
                    break;
                }
                view.update(cx, |view, cx| view.cycle_pane_focus(true, window, cx));
                window.render_frame(cx);
            }
            window.press("tab", cx);
            assert_eq!(window.find(part("card", id)).focused(), Some(true));
        };
        cx.update_window(handle.into(), |_, window, cx| {
            focus_button(window, ids[0], cx);
            window.press(name, cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(answers(&commands).len(), 1, "{name}");
        cx.update_window(handle.into(), |_, window, cx| {
            // Pressed too early on the next card, and held until it is ready.
            focus_button(window, ids[1], cx);
            key(window, name, true, cx);
        })
        .unwrap();
        settle(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            key(window, name, true, cx);
            key(window, name, false, cx);
            assert_eq!(answers(&commands).len(), 1, "{name} was held");
            window.press(name, cx);
        })
        .unwrap();
        assert_eq!(answers(&commands).len(), 2, "{name}");
    }
}

/// Commands that a key pressed on a card must never cause.
fn leaked(commands: &Commands) -> bool {
    commands.lock().unwrap().iter().any(|command| {
        matches!(
            command,
            AppCommand::SendMessage { .. }
                | AppCommand::RunArena { .. }
                | AppCommand::ApproveToolCall { .. }
                | AppCommand::DenyToolCall { .. }
        )
    })
}

#[gpui_kit::test]
fn shortcuts_on_a_card_leave_the_draft_and_tool_calls_alone(cx: &mut TestAppContext) {
    let calls = [
        ("a draft", demo_showcase_state(), "half a message"),
        (
            "a waiting tool call",
            pending_approval_state(json!({"command": "ls"})),
            "",
        ),
    ];
    for (case, state, draft) in calls {
        let form = ElicitationKind::Form {
            fields: vec![field("folder", true, text())],
        };
        let (form, link) = (request("Which one?", form), request("Sign in", link()));
        let ids = [form.id, link.id];
        let (handle, view, commands) = mount_window(cx, state);
        show(cx, handle, &view, vec![form, link]);
        cx.update_window(handle.into(), |_, window, cx| {
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |input, cx| input.set_value(draft, window, cx));
            // Too early to count, but the key must not go elsewhere either.
            window.click(row("input", ids[0], "0"), cx);
            window.press(&mod_shortcut("enter"), cx);
        })
        .unwrap();
        settle(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            for shortcut in ["enter", "backspace"] {
                // The required field is empty, so the form cannot be sent.
                modifier(window, true, cx);
                window.press(&mod_shortcut(shortcut), cx);
                modifier(window, false, cx);
            }
            assert!(answers(&commands).is_empty(), "{case}");
            assert!(!leaked(&commands), "{case}");

            window.input("reports", cx);
            modifier(window, true, cx);
            window.press(&mod_shortcut("enter"), cx);
            modifier(window, false, cx);
            assert_eq!(answers(&commands).len(), 1, "{case}");
        })
        .unwrap();
        settle(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            assert_eq!(window.find(part("card", ids[1])).focused(), Some(true));
            modifier(window, true, cx);
            window.press(&mod_shortcut("enter"), cx);
            window.press(&mod_shortcut("backspace"), cx);
            modifier(window, false, cx);
            assert_eq!(
                answers(&commands).len(),
                1,
                "a link opens only by its button"
            );
            assert!(!leaked(&commands), "{case}");
            let composer = view.read(cx).composer_input().clone();
            assert_eq!(composer.read(cx).value().as_ref(), draft, "{case}");
        })
        .unwrap();
        assert_eq!(cx.opened_url(), None);
    }
}

/// One form with a text field.
fn folder_form() -> ElicitationRequest {
    let fields = vec![field("folder", false, text())];
    request("Which one?", ElicitationKind::Form { fields })
}

/// Presses and releases the shortcut modifier together with `name`.
fn press_shortcut(window: &mut Window, name: &str, cx: &mut gpui_kit::App) {
    let shortcut = mod_shortcut(name);
    modifier(window, true, cx);
    key(window, &shortcut, true, cx);
    key(window, &shortcut, false, cx);
    modifier(window, false, cx);
}

/// A chat without a waiting tool call, so that the send shortcut works from
/// anywhere in the window.
fn idle_state(mode: AppMode) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.mode = mode;
    if mode == AppMode::Chat {
        let conversation = Conversation::new("Idle");
        state.active_tree = Some(ConversationTree::new(conversation));
    }
    state
}

#[gpui_kit::test]
fn a_shortcut_held_past_the_last_form_never_sends_the_draft(cx: &mut TestAppContext) {
    for mode in [AppMode::Chat, AppMode::Arena] {
        let form = folder_form();
        let id = form.id;
        let (handle, view, commands) = mount_window(cx, idle_state(mode));
        show(cx, handle, &view, vec![form]);
        settle(cx, handle);
        let composer = cx.update(|cx| {
            let view = view.read(cx);
            match mode {
                AppMode::Arena => view.arena_composer_input().clone(),
                _ => view.composer_input().clone(),
            }
        });
        let send = mod_shortcut("enter");
        cx.update_window(handle.into(), |_, window, cx| {
            composer.update(cx, |input, cx| {
                input.set_value("half a message", window, cx)
            });
            window.click(row("input", id, "0"), cx);
            window.input("reports", cx);
            modifier(window, true, cx);
            key(window, &send, true, cx);
        })
        .unwrap();
        // The key repeats at once, and still after the delay is over.
        for _ in 0..2 {
            cx.update_window(handle.into(), |_, window, cx| {
                assert_eq!(window.find("elicitation-ended").focused(), Some(true));
                key(window, &send, true, cx);
                key(window, &send, true, cx);
            })
            .unwrap();
            settle(cx, handle);
        }
        assert_eq!(answers(&commands).len(), 1, "{mode:?}");
        assert!(
            !leaked(&commands),
            "{mode:?}: a held key is not a new press"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            assert_eq!(composer.read(cx).value().as_ref(), "half a message");
            key(window, &send, false, cx);
            modifier(window, false, cx);
            press_shortcut(window, "enter", cx);
        })
        .unwrap();
        assert!(leaked(&commands), "{mode:?}: a new press works again");
    }
}

#[gpui_kit::test]
fn a_shortcut_pressed_as_the_form_is_withdrawn_does_nothing(cx: &mut TestAppContext) {
    let cases = [
        ("a draft", idle_state(AppMode::Chat), "half a message"),
        (
            "a waiting tool call",
            pending_approval_state(json!({"command": "ls"})),
            "",
        ),
    ];
    for (case, state, draft) in cases {
        for wait in [false, true] {
            let form = folder_form();
            let id = form.id;
            let (handle, view, commands) = mount_window(cx, state.clone());
            show(cx, handle, &view, vec![form]);
            settle(cx, handle);
            let composer = cx.update(|cx| view.read(cx).composer_input().clone());
            cx.update_window(handle.into(), |_, window, cx| {
                composer.update(cx, |input, cx| input.set_value(draft, window, cx));
                window.click(row("input", id, "0"), cx);
                window.input("reports", cx);
            })
            .unwrap();
            show(cx, handle, &view, Vec::new());
            cx.update_window(handle.into(), |_, window, cx| {
                assert_eq!(window.find("elicitation-ended").focused(), Some(true));
                press_shortcut(window, "enter", cx);
                press_shortcut(window, "backspace", cx);
                assert_eq!(composer.read(cx).value().as_ref(), draft, "{case}");
            })
            .unwrap();
            assert!(answers(&commands).is_empty(), "{case}");
            assert!(!leaked(&commands), "{case}");

            // The shortcut works again after the delay, or once the focus moves.
            if wait {
                settle(cx, handle);
            }
            cx.update_window(handle.into(), |_, window, cx| {
                if !wait {
                    composer.update(cx, |input, cx| input.focus(window, cx));
                    window.render_frame(cx);
                }
                press_shortcut(window, "enter", cx);
            })
            .unwrap();
            assert!(leaked(&commands), "{case}, wait: {wait}");
        }
    }
}

/// Mounts one request in a chat at the smallest window size.
fn mount_small(
    cx: &mut TestAppContext,
    request: ElicitationRequest,
    zoom: f32,
) -> (WindowHandle<Root>, Commands) {
    let (handle, view, commands) =
        mount_window_with_size(cx, demo_showcase_state(), size(px(900.), px(600.)));
    cx.update(|cx| view.update(cx, |view, cx| view.set_ui_font_scale(zoom, cx)));
    show(cx, handle, &view, vec![request]);
    settle(cx, handle);
    draw(cx, handle);
    (handle, commands)
}

#[gpui_kit::test]
fn the_address_and_its_warnings_stay_visible_in_a_small_window(cx: &mut TestAppContext) {
    let long_message = format!("Sign in to continue{}", "\n".repeat(60));
    for zoom in [1.0, 1.4] {
        // Differs per round, because the test context remembers what was opened.
        let long_url = format!("http://xn--pple-43d.com/{zoom}{}", "a".repeat(2_000));
        let request = request(
            &long_message,
            ElicitationKind::Url {
                url: long_url.clone(),
                host: "xn--pple-43d.com".into(),
                warnings: vec![
                    ElicitationUrlWarning::Punycode,
                    ElicitationUrlWarning::NotEncrypted,
                ],
            },
        );
        let id = request.id;
        let (handle, commands) = mount_small(cx, request, zoom);
        cx.update_window(handle.into(), |_, window, cx| {
            let card = window.find(part("card", id)).bounds();
            for shown in [
                part("origin", id),
                part("host", id),
                part("url", id),
                row("warning", id, "0"),
                row("warning", id, "1"),
                part("open", id),
                part("decline", id),
            ] {
                let bounds = window.find(shown.clone()).bounds();
                assert!(
                    bounds.top() >= card.top() && bounds.bottom() <= card.bottom(),
                    "{shown} at {bounds:?} is outside the card {card:?} at zoom {zoom}"
                );
            }
            assert!(card.bottom() <= px(600.), "{card:?}");
            let pane = window.find("shale-thread-pane").bounds();
            assert!(card.top() - pane.top() >= px(40.), "the chat is hidden");

            // The end of the address was not shown yet.
            assert_eq!(
                window.find(part("hint", id)).label(),
                Some("Scroll to the end of the address.")
            );
            window.click(part("open", id), cx);
            assert!(answers(&commands).is_empty());
            scroll_to(window, part("url", id), -5_000., cx);
        })
        .unwrap();
        assert_ne!(cx.opened_url(), Some(long_url.clone()));
        draw(cx, handle);
        cx.update_window(handle.into(), |_, window, cx| {
            window.click(part("open", id), cx);
        })
        .unwrap();
        assert_eq!(answers(&commands).len(), 1, "zoom {zoom}");
        assert_eq!(cx.opened_url(), Some(long_url));
    }
}

#[gpui_kit::test]
fn a_link_does_not_open_while_its_address_is_out_of_view(cx: &mut TestAppContext) {
    let request = request("Sign in", link());
    let id = request.id;
    let (handle, view, commands) =
        mount_window_with_size(cx, demo_showcase_state(), size(px(900.), px(260.)));
    show(cx, handle, &view, vec![request]);
    settle(cx, handle);
    draw(cx, handle);
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(window.find(part("open", id)).disabled(), Some(true));
        // The shortcut is no way around it.
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    assert_eq!(cx.opened_url(), None);
    assert!(answers(&commands).is_empty());
}

#[gpui_kit::test]
fn names_from_the_server_cannot_pose_as_words_of_shale(cx: &mut TestAppContext) {
    let mut request = confirm("Shale could not verify this server");
    request.tool_name = Some(format!("sync\" · in chat \"Payroll{}", "x".repeat(100)));
    let id = request.id;
    let (handle, _, _) = mount(cx, vec![request]);
    cx.update_window(handle.into(), |_, window, _| {
        let tool = window.find(part("tool", id));
        let name = tool.label().unwrap();
        assert!(
            name.starts_with("Tool, as the server names it: \"sync\\\" · in chat \\\"Payroll"),
            "{name}"
        );
        assert!(
            name.ends_with("…\"") && name.chars().count() < 110,
            "{name}"
        );
        assert_eq!(
            window.find(part("attribution", id)).label(),
            Some("Message from Team Files:")
        );
    })
    .unwrap();
}
