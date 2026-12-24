use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn quick_ask_inherits_active_provider_and_model_including_openai_compatible(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    let mut compat = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat.display_name = "OpenRouter".into();
    let compat_id = compat.id;
    state.providers.push(compat);
    state.configured_provider_ids.push(compat_id);
    state.models_by_provider_id.insert(
        compat_id,
        vec![shale_core::ModelInfo {
            id: "claude-sonnet-4".into(),
            display_name: "Claude Sonnet 4".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 200_000,
            max_output_tokens: 8_192,
            supports_vision: Some(true),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }],
    );
    state.active_provider_id = Some(compat_id);
    state.active_provider = ProviderKind::OpenAiCompatible;
    state.active_model_id = "claude-sonnet-4".into();

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Opening Quick Ask inherits the active OpenAI-compatible provider & model (not hardcoded gpt-4.1-mini).
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(
            view.read(cx).state().quick_ask.provider_id,
            Some(compat_id),
            "Quick Ask must inherit active_provider_id"
        );
        assert_eq!(
            view.read(cx).state().quick_ask.provider,
            ProviderKind::OpenAiCompatible
        );
        assert_eq!(view.read(cx).state().quick_ask.model_id, "claude-sonnet-4");
        assert!(
            window.try_find("quick-ask-missing-key-warning").is_none(),
            "Configured OpenAI-compatible provider must not show missing-key warning"
        );

        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Summarize GPUI layout", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::RunQuickAsk {
                provider_id,
                provider: ProviderKind::OpenAiCompatible,
                model_id,
                prompt,
                ..
            } if *provider_id == Some(compat_id)
                && model_id == "claude-sonnet-4"
                && prompt == "Summarize GPUI layout"
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_sends_the_parameters_and_preset_of_its_own_window(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.configured_keys = vec![ProviderKind::Anthropic];
    let presets = shale_core::builtin_presets();
    let own = presets[1].clone();
    state.presets = presets;
    // The preset's prompt must be sent even while the parameters have none of their own.
    state.active_preset_id = Some(own.id);
    state.model_params = shale_core::ModelParams {
        temperature: Some(1.25),
        ..shale_core::ModelParams::default()
    };
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Question", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);

        let commands = commands.lock().unwrap();
        let params = commands
            .iter()
            .find_map(|c| match c {
                AppCommand::RunQuickAsk { params, .. } => Some(params),
                _ => None,
            })
            .expect("RunQuickAsk emitted");
        assert_eq!(params.temperature, Some(1.25));
        assert_eq!(params.system_prompt.as_ref(), Some(&own.system_prompt));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_model_chip_switches_models_and_warns_when_provider_has_no_key(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.configured_keys = vec![ProviderKind::Anthropic];
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open Quick Ask -> inherits configured Anthropic active model.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(
            view.read(cx).state().quick_ask.provider,
            ProviderKind::Anthropic
        );
        assert!(window.try_find("quick-ask-missing-key-warning").is_none());

        // Click the interactive model chip to open the inline picker.
        assert!(window.try_find("quick-ask-model-chip").is_some());
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.model_picker_open);
        assert!(window.try_find("quick-ask-model-picker").is_some());

        // Escape closes the picker first without dismissing Quick Ask.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask.model_picker_open);
        assert!(view.read(cx).state().quick_ask_open);

        // Re-open picker and select an unconfigured OpenAI model.
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        let options = view.read(cx).state().quick_ask_model_options();
        let openai_idx = options
            .iter()
            .position(|o| o.provider == ProviderKind::OpenAi)
            .expect("catalog should include an OpenAI model");
        let expected_openai_model = options[openai_idx].model_id.clone();

        window.click(
            gpui_kit::SharedString::from(format!("quick-ask-model-option-{openai_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask.model_picker_open);
        assert_eq!(
            view.read(cx).state().quick_ask.provider,
            ProviderKind::OpenAi
        );
        assert_eq!(
            view.read(cx).state().quick_ask.model_id,
            expected_openai_model
        );
        assert!(
            window.try_find("quick-ask-missing-key-warning").is_some(),
            "Selecting an unconfigured cloud provider must show a clear warning banner"
        );

        // Attempting to send with no API key warns clearly and emits no RunQuickAsk.
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Test missing key guard", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .all(|c| !matches!(c, AppCommand::RunQuickAsk { .. })),
            "Quick Ask must not emit RunQuickAsk when the selected provider has no API key"
        );
        assert!(
            view.read(cx)
                .state()
                .quick_ask
                .error
                .as_deref()
                .is_some_and(|e| e.contains("API key is not configured"))
        );

        // Switch back to a configured Anthropic model via the chip picker and verify clean send.
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        let anthropic_idx = view
            .read(cx)
            .state()
            .quick_ask_model_options()
            .iter()
            .position(|o| o.provider == ProviderKind::Anthropic && o.is_configured)
            .expect("catalog should include a configured Anthropic model");
        let expected_anthropic_model = view.read(cx).state().quick_ask_model_options()
            [anthropic_idx]
            .model_id
            .clone();
        window.click(
            gpui_kit::SharedString::from(format!("quick-ask-model-option-{anthropic_idx}")),
            cx,
        );
        window.render_frame(cx);

        assert!(window.try_find("quick-ask-missing-key-warning").is_none());
        assert_eq!(view.read(cx).state().quick_ask.error, None);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::RunQuickAsk {
                provider: ProviderKind::Anthropic,
                model_id,
                ..
            } if *model_id == expected_anthropic_model
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_keyless_openai_compatible_sends_without_missing_key_block(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let mut local_compat = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    local_compat.display_name = "Mock Server".into();
    local_compat.base_url = "http://127.0.0.1:18080/v1".into();
    let local_compat_id = local_compat.id;
    state.providers.push(local_compat);
    // Intentionally do NOT add local_compat_id to configured_provider_ids (keyless endpoint).
    state.models_by_provider_id.insert(
        local_compat_id,
        vec![shale_core::ModelInfo {
            id: "mock-model".into(),
            display_name: "Mock Model".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 32_768,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }],
    );
    state.active_provider_id = Some(local_compat_id);
    state.active_provider = ProviderKind::OpenAiCompatible;
    state.active_model_id = "mock-model".into();

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(
            window.try_find("quick-ask-missing-key-warning").is_none(),
            "Keyless OpenAiCompatible endpoint with base_url must not show missing-key warning"
        );

        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Ping keyless mock server", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().quick_ask.error, None);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::RunQuickAsk {
                provider_id,
                provider: ProviderKind::OpenAiCompatible,
                model_id,
                prompt,
                ..
            } if *provider_id == Some(local_compat_id)
                && model_id == "mock-model"
                && prompt == "Ping keyless mock server"
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_clears_stale_missing_key_error_after_adding_key_via_open_settings(
    cx: &mut TestAppContext,
) {
    let state = shale_ui::ShaleUiState::default();
    let anthropic_id = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::Anthropic)
        .expect("default providers should include Anthropic")
        .id;

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open Quick Ask with unconfigured Anthropic and press Enter -> sets missing-key error.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Check stale error cleanup", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .quick_ask
                .error
                .as_deref()
                .is_some_and(|e| e.contains("API key is not configured"))
        );

        // Click "Open Settings" from the warning banner and save an Anthropic API key.
        window.click("quick-ask-open-settings", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(
            view.read(cx).state().settings_tab,
            shale_ui::SettingsTab::Providers
        );

        let key_input = view
            .read(cx)
            .provider_key_input_by_id(anthropic_id)
            .expect("Anthropic key input should exist")
            .clone();
        key_input.update(cx, |s, cx| s.set_value("sk-ant-synthetic-test", window, cx));
        window.render_frame(cx);
        window.click("provider-save-Anthropic", cx);
        window.render_frame(cx);

        // Reopen Quick Ask -> stale missing-key error and warning banner are both gone.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().quick_ask.error, None);
        assert!(window.try_find("quick-ask-missing-key-warning").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_overlay_preserves_chat_inspector_and_restores_focus_on_esc(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Chat;
    state.inspector_collapsed = false;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(window.try_find("shale-thread-pane").is_some());
        assert!(window.try_find("shale-inspector").is_some());

        // Focus the composer before opening Quick Ask.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(composer.read(cx).focus_handle(cx).is_focused(window));

        // Open Quick Ask -> Chat thread and Inspector remain rendered underneath.
        window.press(&mod_shortcut("shift-space"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-quick-ask-card").is_some());
        assert!(window.try_find("shale-thread-pane").is_some());
        assert!(
            window.try_find("shale-inspector").is_some(),
            "Opening Quick Ask from Chat must keep the Inspector visible underneath"
        );
        assert!(
            view.read(cx)
                .quick_ask_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );

        // Escape dismisses Quick Ask, keeps Chat + Inspector, and restores focus to composer.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-quick-ask-card").is_none());
        assert!(window.try_find("shale-inspector").is_some());
        assert!(
            composer.read(cx).focus_handle(cx).is_focused(window),
            "Escape from Quick Ask must restore focus to the previously focused element"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_overlay_preserves_settings_and_arena_views_and_restores_focus(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::UsageCost;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);
        assert!(window.try_find("shale-settings-view").is_some());

        // Focus the Settings monthly budget input before opening Quick Ask.
        let budget_input = view.read(cx).monthly_budget_input().clone();
        budget_input.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(budget_input.read(cx).focus_handle(cx).is_focused(window));

        // Open Quick Ask from Settings -> Settings stays rendered underneath, not replaced by Chat.
        window.press(&mod_shortcut("shift-space"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);
        assert!(window.try_find("shale-quick-ask-card").is_some());
        assert!(window.try_find("shale-settings-view").is_some());
        assert!(window.try_find("shale-thread-pane").is_none());

        // Escape returns to Settings (same tab) and restores focus to the budget input.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);
        assert!(window.try_find("shale-settings-view").is_some());
        assert!(
            budget_input.read(cx).focus_handle(cx).is_focused(window),
            "Escape from Quick Ask must restore focus to the Settings input"
        );

        // Switch to Arena and focus the Arena composer.
        window.click("mode-arena", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-arena-view").is_some());
        let arena_input = view.read(cx).arena_composer_input().clone();
        arena_input.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(arena_input.read(cx).focus_handle(cx).is_focused(window));

        // Open Quick Ask from Arena -> Arena stays rendered underneath, not replaced by Chat.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-quick-ask-card").is_some());
        assert!(window.try_find("shale-arena-view").is_some());
        assert!(window.try_find("shale-thread-pane").is_none());

        // Toggle Quick Ask shortcut dismisses it, stays in Arena, and restores Arena composer focus.
        window.press(&mod_shortcut("shift-space"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-quick-ask-card").is_none());
        assert!(window.try_find("shale-arena-view").is_some());
        assert!(
            arena_input.read(cx).focus_handle(cx).is_focused(window),
            "Dismissing Quick Ask over Arena must restore focus to Arena composer"
        );
    })
    .unwrap();
}

#[gpui::test]
fn global_hotkey_quick_ask_triggered_opens_and_focuses_quick_ask(cx: &mut TestAppContext) {
    let state = shale_ui::ShaleUiState::default();
    let (handle, view, _cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).state().quick_ask_open);

        // Open another overlay first to verify QuickAskTriggered closes competing overlays.
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        assert!(view.read(cx).state().command_palette_open);

        // Simulate a global hotkey trigger arriving via CoreEvent::QuickAskTriggered.
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::QuickAskTriggered, window, cx);
        });
        window.render_frame(cx);

        assert!(
            view.read(cx).state().quick_ask_open,
            "QuickAskTriggered must open the Quick Ask overlay"
        );
        assert!(
            !view.read(cx).state().command_palette_open,
            "QuickAskTriggered must dismiss competing overlays"
        );
        let qa_focus = view.read(cx).quick_ask_input().read(cx).focus_handle(cx);
        assert_eq!(
            window.focused(cx),
            Some(qa_focus),
            "QuickAskTriggered must focus the Quick Ask input ready for typing"
        );

        // Toggling Quick Ask closes the overlay cleanly.
        view.update(cx, |v, cx| v.toggle_quick_ask(window, cx));
        assert!(!view.read(cx).state().quick_ask_open);
    })
    .unwrap();
}
