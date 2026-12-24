use shale_core::ProviderConfig;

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
