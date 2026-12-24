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
    state.providers_loaded = true;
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

/// Every request that a window can start, with a preset from before presets recorded their
/// provider and two OpenAI cards that it can mean. First nothing may leave the window. After the
/// user chose a card, everything has to go to that one.
#[gpui_kit::test]
fn older_preset_sends_nothing_on_any_path_until_the_user_chooses(cx: &mut TestAppContext) {
    let gateway = ProviderConfig {
        base_url: "https://llm.corp.example/v1".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    let mut providers = ProviderConfig::default_configs();
    providers.push(gateway.clone());
    let preset = AssistantPreset {
        id: shale_core::PresetId::new(),
        default_provider: Some(ProviderKind::OpenAi),
        default_model: Some("corp-model".into()),
        ..shale_core::builtin_presets().remove(0)
    };
    for user_chose in [false, true] {
        let mut state = shale_ui::ShaleUiState::default();
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: None,
        });
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            configured_keys: vec![ProviderKind::OpenAi],
            configured_provider_ids: providers.iter().map(|c| c.id).collect(),
            providers: providers.clone(),
        });
        let conversation = Conversation::new("Work");
        let mut tree = ConversationTree::new(conversation.clone());
        let question = tree
            .insert_message(Message::user(conversation.id, None, "hello"))
            .expect("user message");
        tree.insert_message(Message::assistant(
            conversation.id,
            Some(question),
            ProviderKind::OpenAi,
            "corp-model",
            "partial answer",
            MessageStatus::Cancelled,
        ))
        .expect("assistant message");
        state.active_tree = Some(tree);
        state.rebuild_active_path_cache();
        state.apply_preset(&preset);
        if user_chose {
            state.select_model_with_provider(Some(gateway.id), gateway.kind, "corp-model");
        }

        let (handle, view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            commands.lock().unwrap().clear();
            window.dispatch_action(Box::new(shale_ui::actions::RegenerateConversationTitle), cx);
            window.render_frame(cx);
            window.click("msg-continue-1", cx);
            window.render_frame(cx);
            window.hover(("msg-row", 1usize), cx);
            window.click(("msg-regen", 1usize), cx);
            window.render_frame(cx);
            window.dispatch_action(Box::new(shale_ui::actions::CompactActiveBranch), cx);
            window.render_frame(cx);

            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| s.set_value("follow-up", window, cx));
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
            window.render_frame(cx);

            window.hover(("msg-row", 0usize), cx);
            window.click(("msg-edit-branch", 0usize), cx);
            window.render_frame(cx);
            composer.update(cx, |s, cx| s.set_value("edited", window, cx));
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
            window.render_frame(cx);

            window.click("titlebar-quick-ask", cx);
            window.render_frame(cx);
            let quick_ask = view.read(cx).quick_ask_input().clone();
            quick_ask.update(cx, |s, cx| {
                s.set_value("quick question", window, cx);
                s.focus(window, cx);
            });
            window.render_frame(cx);
            window.press("enter", cx);
            window.render_frame(cx);
            window.click("quick-ask-promote", cx);
            window.render_frame(cx);
        })
        .unwrap();

        let mut sent = std::collections::BTreeMap::new();
        for command in commands.lock().unwrap().iter() {
            let (path, provider_id) = match command {
                AppCommand::RegenerateTitle { provider_id, .. } => ("title", *provider_id),
                AppCommand::Regenerate { provider_id, .. } => ("regenerate", *provider_id),
                AppCommand::CompactBranch { provider_id, .. } => ("compact", *provider_id),
                AppCommand::SendMessage {
                    provider_id,
                    content,
                    ..
                } if content == "Continue" => ("continue", *provider_id),
                AppCommand::SendMessage { provider_id, .. } => ("send", *provider_id),
                AppCommand::EditAndBranch { provider_id, .. } => ("edit", *provider_id),
                AppCommand::RunQuickAsk { provider_id, .. } => ("quick ask", *provider_id),
                // The first message of the new chat waits here until the engine has created it.
                AppCommand::CreateConversation { .. } => {
                    let pending = cx.update(|cx| {
                        let pending = view.read(cx).state().pending_send.clone();
                        pending.and_then(|send| send.provider_id)
                    });
                    ("promote", pending)
                }
                _ => continue,
            };
            sent.insert(path, provider_id);
        }
        if user_chose {
            let paths = [
                "title",
                "regenerate",
                "compact",
                "continue",
                "send",
                "edit",
                "quick ask",
                "promote",
            ];
            let expected = paths.map(|path| (path, Some(gateway.id))).into();
            assert_eq!(sent, expected);
        } else {
            assert!(sent.is_empty(), "{sent:?}");
        }
    }
}

#[gpui_kit::test]
fn preset_editor_offers_each_provider_when_a_built_in_kind_has_two(cx: &mut TestAppContext) {
    let gateway = ProviderConfig {
        base_url: "https://llm.corp.example/v1".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    let mut state = demo_showcase_state();
    state.providers = ProviderConfig::default_configs();
    let claude = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::Anthropic)
        .cloned()
        .expect("default provider");
    state.providers.push(gateway.clone());
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        for button in [
            format!("settings-preset-instance-{}", gateway.id),
            format!("settings-preset-provider-{}", claude.kind.display_name()),
        ] {
            window.render_frame(cx);
            let name = view.read(cx).new_preset_name_input().clone();
            name.update(cx, |s, cx| s.set_value("Work", window, cx));
            window.click(button, cx);
            window.render_frame(cx);
            window.click("settings-save-preset-btn", cx);
            window.render_frame(cx);
        }
    })
    .unwrap();
    let commands = commands.lock().unwrap();
    let saved: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::SavePreset { preset } => preset.default_instance.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        saved,
        [PresetInstance::of(&gateway), PresetInstance::of(&claude)]
    );
}

/// The provider of the active preset was removed. Selecting another one in the editor answers the
/// question, while the last one left never takes over by itself.
#[gpui_kit::test]
fn editing_the_active_preset_answers_the_question_after_a_removal(cx: &mut TestAppContext) {
    let hosted = ProviderConfig::for_kind(ProviderKind::OpenAi);
    let local = ProviderConfig {
        base_url: "http://localhost:9000/v1".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    let preset = AssistantPreset {
        id: shale_core::PresetId::new(),
        default_provider: Some(local.kind),
        default_instance: Some(PresetInstance::of(&local)),
        default_model: Some("qwen".into()),
        ..shale_core::builtin_presets().remove(0)
    };
    let providers = |providers: Vec<ProviderConfig>| CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: Vec::new(),
        configured_provider_ids: Vec::new(),
    };
    let presets = |preset: &AssistantPreset| CoreEvent::PresetsUpdated {
        presets: vec![preset.clone()],
        active_preset_id: Some(preset.id),
    };
    let mut state = demo_showcase_state();
    let _ = state.apply_core_event(providers(vec![hosted.clone(), local]));
    let _ = state.apply_core_event(presets(&preset));
    state.apply_preset(&preset);
    let _ = state.apply_core_event(providers(vec![hosted.clone()]));
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    assert!(state.active_request_provider_id().is_err());

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        for button in [
            "settings-edit-preset-0".to_owned(),
            format!("settings-preset-provider-{}", hosted.kind.display_name()),
            "settings-save-preset-btn".to_owned(),
        ] {
            let button = gpui_kit::SharedString::from(button);
            scroll_settings_until_visible(window, button.clone(), cx);
            window.click(button, cx);
            window.render_frame(cx);
        }
        let saved = commands.lock().unwrap().iter().find_map(|c| match c {
            AppCommand::SavePreset { preset } => Some(preset.clone()),
            _ => None,
        });
        let saved = saved.expect("saved preset");
        view.update(cx, |v, cx| v.apply_core_event(presets(&saved), window, cx));
        assert_eq!(
            view.read(cx).state().active_request_provider_id(),
            Ok(Some(hosted.id))
        );
    })
    .unwrap();
}

/// Two windows, and the stored providers arrive after the user has already acted in one.
#[gpui_kit::test]
fn shipped_preset_applied_during_the_start_keeps_the_local_server(cx: &mut TestAppContext) {
    let hosted = ProviderConfig::for_kind(ProviderKind::OpenAi);
    let local = ProviderConfig {
        base_url: "http://localhost:9000/v1".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    let shipped = shale_core::builtin_presets()
        .into_iter()
        .find(|p| p.default_provider == Some(ProviderKind::OpenAi) && p.hotkey_slot.is_some())
        .expect("shipped OpenAI preset with a shortcut");
    let slot = shipped.hotkey_slot.expect("shortcut");
    let start = [
        CoreEvent::PreferencesLoaded {
            preferences: shale_core::AppPreferences {
                active_provider: local.kind,
                active_provider_id: Some(local.id),
                active_provider_id_is_exact: true,
                active_model_id: "qwen".into(),
                ..Default::default()
            },
        },
        CoreEvent::PresetsUpdated {
            presets: shale_core::builtin_presets(),
            active_preset_id: Some(shipped.id),
        },
    ];
    let providers = CoreEvent::ProvidersUpdated {
        providers: vec![hosted, local.clone()],
        configured_keys: vec![ProviderKind::OpenAi],
        configured_provider_ids: Vec::new(),
    };
    let open = |cx: &mut TestAppContext| {
        let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.state_mut().providers_loaded = false;
                for event in start.clone() {
                    v.apply_core_event(event, window, cx);
                }
            });
            window.render_frame(cx);
        })
        .unwrap();
        commands.lock().unwrap().clear();
        (handle, view, commands)
    };
    let (first, first_view, first_commands) = open(cx);
    let (second, second_view, second_commands) = open(cx);

    cx.update_window(first.into(), |_, window, cx| {
        window.press(&mod_shortcut(&slot.to_string()), cx);
        window.render_frame(cx);
        let composer = first_view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("private question", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(composer.read(cx).value().to_string(), "private question");
        let notifications = &first_view.read(cx).state().notifications;
        assert!(notifications.iter().any(|n| n.title == "Still Loading"));
        assert!(
            notifications
                .iter()
                .any(|n| n.message.starts_with("Nothing was sent."))
        );
    })
    .unwrap();
    // Neither sent nor saved, so the second window cannot learn a wrong provider either.
    assert!(first_commands.lock().unwrap().iter().all(|c| !matches!(
        c,
        AppCommand::SavePreferences { .. }
            | AppCommand::SelectPreset { .. }
            | AppCommand::SendMessage { .. }
            | AppCommand::CreateConversation { .. }
    )));

    let mut deliver = |handle: WindowHandle<Root>, view: &Entity<ShaleRootView>, event| {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
        })
        .unwrap();
    };
    deliver(first, &first_view, providers.clone());
    let saved: Vec<_> = first_commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SavePreferences { preferences } => Some(preferences.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].active_provider_id, Some(local.id));
    assert!(
        first_commands.lock().unwrap().iter().any(
            |c| matches!(c, AppCommand::SelectPreset { preset_id } if *preset_id == shipped.id)
        )
    );

    // The second window gets that choice while its own providers are still missing.
    deliver(
        second,
        &second_view,
        CoreEvent::PreferencesLoaded {
            preferences: saved[0].clone(),
        },
    );
    deliver(second, &second_view, providers);
    assert!(second_commands.lock().unwrap().iter().all(|c| !matches!(
        c,
        AppCommand::SavePreferences { .. } | AppCommand::SelectPreset { .. }
    )));
    for view in [&first_view, &second_view] {
        let chosen = cx.update(|cx| view.read(cx).state().active_request_provider_id());
        assert_eq!(chosen, Ok(Some(local.id)));
    }
}
