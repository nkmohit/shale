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
        session_only_provider_ids: Vec::new(),
    }
}

/// A new installation whose preferences have arrived, but not its providers.
fn fresh_state() -> ShaleUiState {
    let mut state = ShaleUiState::default();
    let preferences = state.to_preferences();
    let _ = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
    let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
        presets: state.presets.clone(),
        active_preset_id: state.active_preset_id,
    });
    state
}

fn state_with_keys(keys: &[ProviderKind]) -> ShaleUiState {
    let mut state = fresh_state();
    let event = providers_event(&state, keys);
    let _ = state.apply_core_event(event);
    state
}

#[gpui_kit::test]
fn fresh_profile_with_only_an_openai_key_sends_to_an_openai_model(cx: &mut TestAppContext) {
    let window_size = size(px(1440.), px(900.));
    let (handle, view, commands) = mount_state(cx, fresh_state(), window_size);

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
    })
    .unwrap();
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::StartConversation {
            provider: ProviderKind::OpenAi,
            ..
        }
    )));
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
            window.find("composer-provider-setup-text").label(),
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

/// The composer grows with the zoom and the prose size, and the toasts stand above its buttons.
#[gpui_kit::test]
fn missing_key_toast_leaves_the_setup_buttons_free_at_every_size(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, state_with_keys(&[]));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, _| {
            v.state_mut()
                .push_notification(NotificationLevel::Error, "Stream error", MISSING_KEY);
        });
        for zoom in [0.85, 1.0, 1.4] {
            for prose in [12.0, 14.0, 20.0] {
                view.update(cx, |v, cx| {
                    v.set_ui_font_scale(zoom, cx);
                    v.set_prose_size_px(prose, cx);
                });
                window.render_frame(cx);
                window.render_frame(cx);
                let toast = window.find("shale-toast-stack").bounds();
                for id in ["composer-setup-provider", "composer-switch-model"] {
                    let button = window.find(id).bounds();
                    assert!(
                        toast.bottom() <= button.top() || toast.left() >= button.right(),
                        "{id} at {button:?} is under the toast at {toast:?}, zoom {zoom}, \
                         prose {prose}"
                    );
                }
            }
        }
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
                    usage: None,
                    conversation_id: conv_id,
                    message_id,
                    error: MISSING_KEY.into(),
                    error_kind: None,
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

        // Active conversation shows the error inline instead of duplicating a toast.
        assert!(view.read(cx).state().notifications.is_empty());

        // A toast pushed for the same failure (for example, a background chat)
        // still carries both recovery actions.
        view.update(cx, |v, _| {
            v.state_mut()
                .push_notification(NotificationLevel::Error, "Stream error", MISSING_KEY);
        });
        window.render_frame(cx);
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
                .find("arena-provider-setup-text")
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

/// The stand-in strip offers the way back, and says that the hosted provider gets the chat.
#[gpui_kit::test]
fn local_stand_in_goes_back_to_the_default_only_with_a_click(cx: &mut TestAppContext) {
    let mut state = state_with_keys(&[]);
    let ollama = shale_core::DiscoveredRuntimeSummary {
        preset_id: "ollama".into(),
        display_name: "Ollama".into(),
        kind: ProviderKind::Ollama,
        base_url: "http://127.0.0.1:11434".into(),
        online: true,
        models: vec![shale_core::ModelInfo {
            id: "qwen3:8b".into(),
            display_name: "qwen3:8b".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 32_768,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }],
        detected_server: None,
    };
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![ollama],
    });
    let (handle, view, commands) = mount_window(cx, state);
    let saved = |is_stand_in: bool| {
        commands.lock().unwrap().iter().any(|c| {
            matches!(c, AppCommand::SavePreferences { preferences, .. }
                if preferences.active_model_is_stand_in == is_stand_in)
        })
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("composer-stand-in").is_none());
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("Private", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        let pending = view.read(cx).state().pending_sends.first().cloned();
        assert_eq!(pending.expect("queued").provider, ProviderKind::Ollama);
        assert!(saved(true), "the first message records the stand-in");

        view.update(cx, |v, cx| {
            let event = providers_event(v.state(), &[ProviderKind::Anthropic]);
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_provider, ProviderKind::Ollama);
        assert!(
            window
                .find("composer-stand-in-text")
                .label()
                .is_some_and(|label| label.contains("Anthropic receives this whole chat"))
        );
        window.click("composer-stand-in-return", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_provider,
            ProviderKind::Anthropic
        );
        assert!(window.try_find("composer-stand-in").is_none());
        assert!(saved(false));
    })
    .unwrap();
}
