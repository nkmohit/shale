use shale_core::{ProviderConfig, ReturnedPromptSource};

use super::helpers::*;
use super::*;

/// Two OpenAI-compatible cards and a selected model that neither of them lists.
fn state_with_unclear_model() -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    let mut providers = ProviderConfig::default_configs();
    for base_url in ["http://127.0.0.1:8000/v1", "https://api.example.com/v1"] {
        let mut card = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        card.base_url = base_url.into();
        providers.push(card);
    }
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: Vec::new(),
        configured_provider_ids: Vec::new(),
    });
    let conversation = Conversation::new("Local chat");
    let mut tree = ConversationTree::new(conversation.clone());
    tree.insert_message(Message::user(conversation.id, None, "hello"))
        .expect("user message");
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state.select_model(ProviderKind::OpenAiCompatible, "some-model");
    state
}

#[gpui_kit::test]
fn unclear_provider_sends_nothing_and_keeps_the_prompts(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_unclear_model());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        commands.lock().unwrap().clear();

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("secret", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(composer.read(cx).value().to_string(), "secret");
        let asked = |cx: &gpui_kit::App| {
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Choose a Provider")
        };
        assert!(asked(cx), "the user must be asked to choose");

        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        view.update(cx, |v, _| {
            v.state_mut().select_quick_ask_model(
                None,
                ProviderKind::OpenAiCompatible,
                "some-model",
            );
        });
        let quick_ask = view.read(cx).quick_ask_input().clone();
        quick_ask.update(cx, |s, cx| {
            s.set_value("secret", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.error.is_some());
        assert_eq!(view.read(cx).state().quick_ask.prompt, "secret");

        let sent = commands.lock().unwrap();
        assert!(
            !sent.iter().any(|cmd| matches!(
                cmd,
                AppCommand::SendMessage { .. }
                    | AppCommand::CreateConversation { .. }
                    | AppCommand::RunQuickAsk { .. }
            )),
            "nothing may be sent, got {sent:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn returned_prompt_goes_back_only_to_the_window_that_sent_it(cx: &mut TestAppContext) {
    for submitted_here in [true, false] {
        let mut state = state_with_unclear_model();
        let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
        let edited = state
            .active_tree
            .as_ref()
            .unwrap()
            .conversation()
            .active_leaf;
        state.submitted_chat_prompt = submitted_here.then(|| "secret".to_owned());
        let (handle, view, _commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| s.set_value("typed since", window, cx));
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::PromptReturned {
                        source: ReturnedPromptSource::Chat {
                            conversation_id,
                            editing_message_id: edited,
                        },
                        content: "secret".into(),
                        attachments: Vec::new(),
                    },
                    window,
                    cx,
                );
            });
            let text = |cx: &gpui_kit::App| composer.read(cx).value().to_string();
            if submitted_here {
                assert_eq!(text(cx), "secret");
                assert_eq!(view.read(cx).state().editing_message_id, edited);
                // The text typed since is the draft that comes back when the edit ends.
                composer.update(cx, |s, cx| s.focus(window, cx));
                window.render_frame(cx);
                window.press("escape", cx);
                window.render_frame(cx);
            }
            assert_eq!(text(cx), "typed since");
            assert_eq!(view.read(cx).state().editing_message_id, None);
        })
        .unwrap();
    }
}
