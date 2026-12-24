//! Presets must reach the provider instance they were saved for, or nothing (#571).

use super::helpers::*;
use super::*;
use shale_core::{AssistantPreset, PresetInstance, ProviderConfig};

fn custom_endpoint(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        base_url: base_url.into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    }
}

/// Chat on a hosted endpoint, with a preset saved for a local one that is gone.
fn state_with_unmatched_local_preset() -> shale_ui::ShaleUiState {
    let hosted = custom_endpoint("https://llm.example.com/v1");
    let removed = custom_endpoint("http://127.0.0.1:8000/v1");
    let mut state = shale_ui::ShaleUiState::default();
    state.select_model_with_provider(Some(hosted.id), hosted.kind, "hosted-model");
    state.providers = vec![hosted];
    let preset = AssistantPreset {
        default_provider: Some(removed.kind),
        default_instance: Some(PresetInstance::of(&removed)),
        default_model: Some("qwen".into()),
        ..shale_core::builtin_presets().remove(0)
    };
    state.apply_preset(&preset);
    state
}

#[gpui_kit::test]
fn message_stays_in_the_composer_when_the_local_endpoint_is_missing(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_unmatched_local_preset());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("private question", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().to_string(), "private question");
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Choose a Provider")
        );
    })
    .unwrap();
    assert!(!commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SendMessage { .. } | AppCommand::CreateConversation { .. }
    )));
}

#[gpui_kit::test]
fn quick_ask_keeps_the_prompt_when_the_local_endpoint_is_missing(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_unmatched_local_preset());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("private question", window, cx);
            s.focus(window, cx);
        });
        window.press("enter", cx);
        window.render_frame(cx);
        let quick_ask = &view.read(cx).state().quick_ask;
        assert_eq!(quick_ask.prompt, "private question");
        assert!(quick_ask.error.is_some());
    })
    .unwrap();
    assert!(
        !commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::RunQuickAsk { .. }))
    );
}

#[gpui_kit::test]
fn preset_editor_records_the_chosen_custom_endpoint(cx: &mut TestAppContext) {
    let hosted = custom_endpoint("https://llm.example.com/v1");
    let local = custom_endpoint("http://127.0.0.1:8000/v1");
    let mut state = demo_showcase_state();
    state.providers = vec![hosted, local.clone()];
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let name = view.read(cx).new_preset_name_input().clone();
        name.update(cx, |s, cx| s.set_value("Local vLLM", window, cx));
        window.click(format!("settings-preset-instance-{}", local.id), cx);
        window.render_frame(cx);
        window.click("settings-save-preset-btn", cx);
        window.render_frame(cx);
    })
    .unwrap();
    let expected = PresetInstance::of(&local);
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SavePreset { preset }
            if preset.default_provider == Some(ProviderKind::OpenAiCompatible)
                && preset.default_instance.as_ref() == Some(&expected)
    )));
}

#[gpui_kit::test]
fn quick_ask_with_an_offline_local_preset_never_uses_the_hosted_key(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.providers_loaded = true;
    state.configured_keys = vec![ProviderKind::Anthropic];
    let preset = shale_core::builtin_presets()
        .into_iter()
        .find(|p| p.default_provider == Some(ProviderKind::Ollama))
        .expect("built-in local preset");
    state.apply_preset(&preset);
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("private question", window, cx);
            s.focus(window, cx);
        });
        window.press("enter", cx);
        window.render_frame(cx);
    })
    .unwrap();
    let commands = commands.lock().unwrap();
    let providers: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::RunQuickAsk { provider, .. } => Some(*provider),
            _ => None,
        })
        .collect();
    assert!(!providers.is_empty());
    assert!(
        providers.iter().all(|p| *p == ProviderKind::Ollama),
        "{providers:?}"
    );
}

#[gpui_kit::test]
fn doubtful_provider_of_an_earlier_version_is_saved_as_undecided(cx: &mut TestAppContext) {
    let hosted = custom_endpoint("https://llm.example.com/v1");
    let old_preset = AssistantPreset {
        default_provider: Some(hosted.kind),
        default_instance: None,
        default_model: Some("qwen".into()),
        ..shale_core::builtin_presets().remove(0)
    };
    let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());
    let events = [
        CoreEvent::PreferencesLoaded {
            preferences: shale_core::AppPreferences {
                active_provider: hosted.kind,
                active_provider_id: Some(hosted.id),
                active_model_id: "qwen".into(),
                ..Default::default()
            },
        },
        CoreEvent::ProvidersUpdated {
            providers: vec![hosted],
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
        },
        CoreEvent::PresetsUpdated {
            active_preset_id: Some(old_preset.id),
            presets: vec![old_preset],
        },
    ];
    cx.update_window(handle.into(), |_, window, cx| {
        for event in events {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
        }
    })
    .unwrap();
    let commands = commands.lock().unwrap();
    let saved: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::SavePreferences { preferences } => Some(preferences.active_provider_id),
            _ => None,
        })
        .collect();
    assert_eq!(saved, [Some(shale_core::ProviderId::UNRESOLVED)]);
}
