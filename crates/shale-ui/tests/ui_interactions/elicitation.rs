//! MCP elicitation card: attribution, answers, and links that never open alone.

use super::helpers::*;
use super::*;
use gpui_kit::ScrollDelta;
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

fn mount(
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
            window.find("elicitation-card").label(),
            Some("Team Files is asking for input")
        );
        assert_eq!(
            window.find("elicitation-origin").label(),
            Some("MCP server files · tool move_file")
        );
        assert_eq!(
            window.find("elicitation-message").label(),
            Some("Pick a \"target\"⟨U+202E⟩")
        );

        // Missing answers are explained and nothing is sent.
        window.click("elicitation-accept", cx);
        window.render_frame(cx);
        assert!(window.try_find("elicitation-error-0").is_some());
        assert!(window.try_find("elicitation-error-1").is_some());
        assert!(answers(&commands).is_empty());

        window.click("elicitation-input-0", cx);
        window.input("reports", cx);
        for option in ["elicitation-option-1-0", "elicitation-option-1-1"] {
            window.render_frame(cx);
            window.click(option, cx);
        }
        // The rest of the form is below the fold.
        let down = ScrollDelta::Pixels(point(px(0.), px(-2_000.)));
        window.scroll("elicitation-card", down, cx);
        for option in ["elicitation-check-2", "elicitation-option-3-2"] {
            window.render_frame(cx);
            window.click(option, cx);
        }
        window.render_frame(cx);
        window.click("elicitation-accept", cx);
        window.render_frame(cx);
        assert!(window.try_find("elicitation-card").is_none());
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
            window.find("elicitation-url").label(),
            Some("https://xn--pple-43d.com/connect?state=abc123")
        );
        assert_eq!(
            window.find("elicitation-host").label(),
            Some("xn--pple-43d.com")
        );
        window.click("elicitation-open", cx);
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
        let origin = window.find("elicitation-origin").label().map(str::to_owned);
        assert!(origin.unwrap().ends_with("1 more waiting"));
        window.click("elicitation-decline", cx);
        window.render_frame(cx);
        window.click("elicitation-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("elicitation-card").is_none());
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
    let confirm = |message| request(message, ElicitationKind::Form { fields: Vec::new() });
    let (handle, view, commands) = mount(cx, vec![confirm("Continue?"), confirm("Really?")]);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.state_mut().mode = AppMode::Settings;
            cx.notify();
        });
        window.render_frame(cx);
        window.click("elicitation-accept", cx);
        assert_eq!(answers(&commands).len(), 1, "the card must be reachable");
        window.render_frame(cx);
        assert!(window.try_find("elicitation-card").is_some());

        // Withdrawn by the server, or its tool call ended.
        view.update(cx, |view, cx| {
            let requests = Vec::new();
            view.apply_core_event(CoreEvent::McpElicitationsUpdated { requests }, window, cx);
        });
        window.render_frame(cx);
        assert!(window.try_find("elicitation-card").is_none());
    })
    .unwrap();
}
