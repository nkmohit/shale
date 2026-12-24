use shale_core::{ProviderConfig, ReturnedPromptSource};

use shale_ui::state::SubmittedPrompt;

use super::helpers::*;
use super::*;

/// Two OpenAI-compatible cards and a selected model that neither of them lists.
fn state_with_unclear_model() -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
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
        session_only_provider_ids: Vec::new(),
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
        let notifications = &view.read(cx).state().notifications;
        assert!(
            notifications
                .iter()
                .any(|n| n.message.contains("some-model"))
        );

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
        state.submitted_chat_prompt = submitted_here.then(|| SubmittedPrompt {
            conversation_id: Some(conversation_id),
            editing_message_id: edited,
            content: "secret".to_owned(),
        });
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

/// The engine accepted the prompt, so the same text from another window is not this one's.
#[gpui_kit::test]
fn accepted_prompt_is_not_taken_from_another_window(cx: &mut TestAppContext) {
    let state = state_with_unclear_model();
    let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
    let tree = state.active_tree.clone().unwrap();
    let edited = tree.conversation().active_leaf.unwrap();
    let mut edited_tree = tree.clone();
    edited_tree
        .edit_and_branch(edited, "secret".to_owned(), Vec::new())
        .expect("edit");
    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        for editing_message_id in [None, Some(edited)] {
            let submit = |cx: &mut gpui_kit::App| {
                view.update(cx, |v, _| {
                    v.state_mut().submitted_chat_prompt = Some(SubmittedPrompt {
                        conversation_id: Some(conversation_id),
                        editing_message_id,
                        content: "secret".into(),
                    });
                });
            };
            submit(cx);
            // A refused edit reloads the stored chat first. That is no acceptance.
            let reloaded = CoreEvent::ConversationLoaded {
                tree: Box::new(tree.clone()),
            };
            view.update(cx, |v, cx| v.apply_core_event(reloaded, window, cx));
            assert!(view.read(cx).state().submitted_chat_prompt.is_some());

            let accepted = if editing_message_id.is_some() {
                CoreEvent::ConversationLoaded {
                    tree: Box::new(edited_tree.clone()),
                }
            } else {
                CoreEvent::MessageAdded {
                    conversation_id,
                    message: Box::new(Message::user(conversation_id, Some(edited), "secret")),
                }
            };
            view.update(cx, |v, cx| {
                v.apply_core_event(accepted, window, cx);
                v.apply_core_event(
                    CoreEvent::PromptReturned {
                        source: ReturnedPromptSource::Chat {
                            conversation_id,
                            editing_message_id,
                        },
                        content: "secret".into(),
                        attachments: Vec::new(),
                    },
                    window,
                    cx,
                );
            });
            assert_eq!(
                view.read(cx).composer_input().read(cx).value().to_string(),
                ""
            );
            assert_eq!(view.read(cx).state().editing_message_id, None);
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn unclear_arena_column_holds_back_only_itself(cx: &mut TestAppContext) {
    let mut state = state_with_unclear_model();
    let known = state
        .providers
        .iter()
        .find(|c| c.base_url.contains("127.0.0.1:8000"))
        .unwrap()
        .id;
    let column = |provider_id| shale_core::ArenaTarget {
        provider_id,
        provider_kind: ProviderKind::OpenAiCompatible,
        model_id: "some-model".into(),
        params: shale_core::ModelParams::default(),
    };
    state.mode = AppMode::Arena;
    state.arena_slots_customized = true;
    state.arena_slots = vec![column(None), column(None)];
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).arena_composer_input().clone();
        input.update(cx, |s, cx| s.set_value("secret", window, cx));
        window.render_frame(cx);
        let runs = || {
            let commands = commands.lock().unwrap();
            let runs = commands.iter().filter_map(|c| match c {
                AppCommand::RunArena { targets, .. } => Some(targets.clone()),
                _ => None,
            });
            runs.collect::<Vec<_>>()
        };
        window.click("arena-run-btn", cx);
        window.render_frame(cx);
        assert!(runs().is_empty(), "no column has a card");
        assert_eq!(input.read(cx).value().to_string(), "secret");

        view.update(cx, |v, _| {
            v.state_mut().arena_slots[0] = column(Some(known));
        });
        window.click("arena-run-btn", cx);
        window.render_frame(cx);
        let ids: Vec<_> = runs()[0].iter().map(|t| t.provider_id).collect();
        assert_eq!(ids, [Some(known), Some(shale_core::ProviderId::UNRESOLVED)]);
        let notifications = &view.read(cx).state().notifications;
        assert!(
            notifications
                .iter()
                .any(|n| n.message.starts_with("Column 2 (some-model)"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn local_private_holds_back_an_arena_column_on_a_hosted_card(cx: &mut TestAppContext) {
    let mut state = state_with_unclear_model();
    let mut providers = state.providers.clone();
    let hosted = providers
        .iter_mut()
        .find(|c| c.kind == ProviderKind::Ollama)
        .unwrap();
    hosted.base_url = "https://ollama.example.com".into();
    let hosted = hosted.id;
    let anthropic = providers
        .iter()
        .find(|c| c.kind == ProviderKind::Anthropic)
        .unwrap()
        .id;
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        // Run stays disabled while a column has no key.
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: Vec::new(),
        session_only_provider_ids: Vec::new(),
    });
    let column = |provider_id, provider_kind| shale_core::ArenaTarget {
        provider_id: Some(provider_id),
        provider_kind,
        model_id: "some-model".into(),
        params: shale_core::ModelParams::default(),
    };
    let local_private = state
        .presets
        .iter()
        .find(|p| p.id == shale_core::LOCAL_PRIVATE_PRESET_ID)
        .cloned()
        .unwrap();
    state.apply_preset(&local_private);
    state.mode = AppMode::Arena;
    state.arena_slots_customized = true;
    state.arena_slots = vec![
        column(hosted, ProviderKind::Ollama),
        column(anthropic, ProviderKind::Anthropic),
    ];
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).arena_composer_input().clone();
        input.update(cx, |s, cx| s.set_value("secret", window, cx));
        window.render_frame(cx);
        window.click("arena-run-btn", cx);
        window.render_frame(cx);
        let commands = commands.lock().unwrap();
        let ids = commands.iter().find_map(|c| match c {
            AppCommand::RunArena { targets, .. } => {
                Some(targets.iter().map(|t| t.provider_id).collect::<Vec<_>>())
            }
            _ => None,
        });
        // The engine does not know the preset, so the ID of the hosted card must not reach it.
        assert_eq!(
            ids,
            Some(vec![
                Some(shale_core::ProviderId::UNRESOLVED),
                Some(anthropic)
            ])
        );
        let notifications = &view.read(cx).state().notifications;
        assert!(
            notifications
                .iter()
                .any(|n| n.message.contains("Local Private"))
        );
    })
    .unwrap();
}
