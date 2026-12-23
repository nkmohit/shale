use super::helpers::*;
use super::*;
use shale_ui::ShaleUiState;

const MISSING_KEY: &str = "authentication failed: Anthropic: API key is not configured";

fn providers_event(state: &ShaleUiState, keys: &[ProviderKind]) -> CoreEvent {
    CoreEvent::ProvidersUpdated {
        providers: state.providers.clone(),
        configured_keys: keys.to_vec(),
        configured_provider_ids: state
            .providers
            .iter()
            .filter(|c| keys.contains(&c.kind))
            .map(|c| c.id)
            .collect(),
    }
}

fn state_with_keys(keys: &[ProviderKind]) -> ShaleUiState {
    let mut state = ShaleUiState::default();
    let event = providers_event(&state, keys);
    let _ = state.apply_core_event(event);
    state
}

#[gpui_kit::test]
fn fresh_profile_with_only_an_openai_key_sends_to_an_openai_model(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("composer-provider-setup").is_none(),
            "no warning may flash before the engine reports which keys exist"
        );
        view.update(cx, |v, cx| {
            let event = providers_event(v.state(), &[ProviderKind::OpenAi]);
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_provider, ProviderKind::OpenAi);
        assert!(window.try_find("composer-provider-setup").is_none());

        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("Hello", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        let pending = view.read(cx).state().pending_send.clone();
        assert_eq!(pending.expect("queued send").provider, ProviderKind::OpenAi);
    })
    .unwrap();
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::CreateConversation { .. }))
    );
}

#[gpui_kit::test]
fn unconfigured_profile_shows_setup_notice_that_deep_links_to_the_provider(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, state_with_keys(&[]));
    // A short window keeps the provider cards below the fold.
    cx.simulate_window_resize(handle.into(), size(px(1100.), px(420.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-provider-setup").label(),
            Some("No model is ready yet. Choose a model or add an API key to start.")
        );
        window.click("composer-switch-model", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);

        window.click("composer-setup-provider", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);
    })
    .unwrap();

    // The scroll is applied after the frame that first lays the card out.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let card = window.find("provider-card-Anthropic").bounds();
        assert!(
            card.top() >= px(0.) && card.top() < px(420.),
            "deep link must bring the provider card into view, got {card:?}"
        );
        let key_input = view
            .read(cx)
            .provider_key_input(ProviderKind::Anthropic)
            .expect("Anthropic key input")
            .clone();
        assert!(key_input.read(cx).focus_handle(cx).is_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn missing_key_turn_offers_setup_actions_and_drops_actions_that_need_output(
    cx: &mut TestAppContext,
) {
    let mut state = state_with_keys(&[]);
    let conv = Conversation::new("First run");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let message = Message::assistant(
        conv_id,
        None,
        ProviderKind::Anthropic,
        shale_core::DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let message_id = message.id;
    tree.insert_message(message).expect("insert message");
    state.active_tree = Some(tree);
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamError {
                    conversation_id: conv_id,
                    message_id,
                    error: MISSING_KEY.into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find(("msg-regen", 0usize)).is_some());
        for hidden in ["msg-copy", "msg-copy-plain", "msg-fork"] {
            assert!(window.try_find((hidden, 0usize)).is_none(), "{hidden}");
        }

        window.click(("msg-switch-model", 0usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);

        // The toast for the same failure carries the same two actions.
        assert!(window.try_find("toast-switch-model-0").is_some());
        window.click("toast-add-api-key-0", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert!(view.read(cx).state().notifications.is_empty());

        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        window.click(("msg-add-api-key", 0usize), cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        let key_input = view
            .read(cx)
            .provider_key_input(ProviderKind::Anthropic)
            .expect("Anthropic key input")
            .clone();
        assert!(key_input.read(cx).focus_handle(cx).is_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_run_is_disabled_until_every_slot_has_a_ready_provider(cx: &mut TestAppContext) {
    let mut state = state_with_keys(&[]);
    state.mode = AppMode::Arena;
    state.sync_default_arena_slots();
    let (handle, view, commands) = mount_window(cx, state);
    let run_count = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::RunArena { .. }))
            .count()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).arena_composer_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("Compare", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        assert_eq!(window.find("arena-run-btn").disabled(), Some(true));
        assert!(window.try_find("arena-provider-setup").is_some());

        window.click("arena-run-btn", cx);
        window.press("enter", cx);
        assert_eq!(
            run_count(),
            0,
            "neither click nor Enter may run No key slots"
        );
        assert_eq!(input.read(cx).value().trim(), "Compare");

        view.update(cx, |v, cx| {
            let event = providers_event(v.state(), &[ProviderKind::OpenAi]);
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-provider-setup").is_none());
        window.click("arena-run-btn", cx);
        assert_eq!(run_count(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_notice_rescans_for_a_local_runtime_started_after_launch(cx: &mut TestAppContext) {
    let mut state = state_with_keys(&[ProviderKind::OpenAi]);
    // A scan that found nothing: before it reports, local slots are not held back.
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: Vec::new(),
    });
    state.mode = AppMode::Arena;
    state.sync_default_arena_slots();
    state.arena_slots[0].provider_id = None;
    state.arena_slots[0].provider_kind = ProviderKind::Ollama;
    state.arena_slots[0].model_id = "qwen3:8b".into();
    state.arena_slots_customized = true;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("arena-run-btn").disabled(), Some(true));
        assert!(
            window
                .find("arena-provider-setup")
                .label()
                .is_some_and(|label| label.contains("rescan"))
        );
        window.click("arena-rescan", cx);
        assert!(view.read(cx).state().local_discovery_in_progress);
    })
    .unwrap();
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::DiscoverLocalRuntimes))
    );
}

/// Earlier versions could save a hosted endpoint's ID next to a local provider's kind. The engine
/// picks the endpoint by ID, so sending that pair would take a local chat to the hosted service.
#[gpui_kit::test]
fn saved_mismatch_never_sends_a_local_chat_to_the_hosted_endpoint(cx: &mut TestAppContext) {
    let mut hosted = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    hosted.base_url = "https://api.example.com/v1".into();
    let hosted_id = hosted.id;

    let mut state = ShaleUiState::default();
    let ollama_id = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::Ollama)
        .map(|c| c.id);
    let mut providers = state.providers.clone();
    providers.insert(0, hosted);
    let mut preferences = state.to_preferences();
    preferences.active_provider_id = Some(hosted_id);
    preferences.active_provider = ProviderKind::Ollama;
    preferences.active_model_id = "llama3.2".into();
    let _ = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
    let conv = Conversation::new("Private");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Hi");
    let reply = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Ollama,
        "llama3.2",
        "Hello",
        MessageStatus::Complete,
    );
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("Private prompt", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert_eq!(
            input.read(cx).value().as_ref(),
            "Private prompt",
            "a prompt that is held back must stay in the composer"
        );
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SendMessage { .. }))
        );

        view.update(cx, |v, cx| {
            let event = CoreEvent::ProvidersUpdated {
                providers,
                configured_keys: Vec::new(),
                configured_provider_ids: vec![hosted_id],
            };
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click(("msg-regen", 1usize), cx);
    })
    .unwrap();

    let targets: Vec<_> = commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage { provider_id, .. }
            | AppCommand::Regenerate { provider_id, .. } => Some(*provider_id),
            _ => None,
        })
        .collect();
    assert_eq!(targets, vec![ollama_id, ollama_id]);
}
