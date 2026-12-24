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
    mark_everything_loaded(&mut state);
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
    mark_everything_loaded(&mut state);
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
    let (handle, view, commands) = mount_loading_window(cx);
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
            session_only_provider_ids: Vec::new(),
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
        mark_everything_loaded(&mut state);
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: None,
        });
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            configured_keys: vec![ProviderKind::OpenAi],
            configured_provider_ids: providers.iter().map(|c| c.id).collect(),
            session_only_provider_ids: Vec::new(),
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
                AppCommand::ContinueReply { provider_id, .. } => ("continue", *provider_id),
                AppCommand::SendMessage { provider_id, .. } => ("send", *provider_id),
                AppCommand::EditAndBranch { provider_id, .. } => ("edit", *provider_id),
                AppCommand::RunQuickAsk { provider_id, .. } => ("quick ask", *provider_id),
                // The first message of the new chat waits here until the engine has created it.
                AppCommand::CreateConversation { .. } => {
                    let pending = cx.update(|cx| {
                        let pending = view.read(cx).state().pending_sends.last().cloned();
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
        session_only_provider_ids: Vec::new(),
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

/// A hosted OpenAI card and a server on this computer that was imported as "OpenAI".
fn hosted_and_local_openai() -> (ProviderConfig, ProviderConfig) {
    let hosted = ProviderConfig::for_kind(ProviderKind::OpenAi);
    let local = ProviderConfig {
        base_url: "http://localhost:9000/v1".into(),
        display_name: "Office Server".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAi)
    };
    (hosted, local)
}

/// A shipped preset that names OpenAI and has a shortcut.
fn shipped_openai_preset() -> AssistantPreset {
    shale_core::builtin_presets()
        .into_iter()
        .find(|p| p.default_provider == Some(ProviderKind::OpenAi) && p.hotkey_slot.is_some())
        .expect("shipped OpenAI preset with a shortcut")
}

/// The stored preferences and presets of a chat on `local`.
fn stored_chat_on(local: &ProviderConfig) -> [CoreEvent; 2] {
    [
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
            active_preset_id: None,
        },
    ]
}

fn stored_providers(providers: &[&ProviderConfig]) -> CoreEvent {
    CoreEvent::ProvidersUpdated {
        providers: providers.iter().map(|c| (*c).clone()).collect(),
        configured_keys: vec![ProviderKind::OpenAi],
        configured_provider_ids: providers.iter().map(|c| c.id).collect(),
        session_only_provider_ids: Vec::new(),
    }
}

fn run_palette_entry(
    query: &str,
    window: &mut gpui_kit::Window,
    view: &Entity<ShaleRootView>,
    cx: &mut gpui_kit::App,
) {
    window.press(&mod_shortcut("k"), cx);
    let input = view.read(cx).palette_input().clone();
    input.update(cx, |s, cx| s.set_value(query.to_owned(), window, cx));
    window.render_frame(cx);
    window.press("enter", cx);
}

fn pick_first_gpt_model(
    target: shale_ui::state::ModelPickerTarget,
    window: &mut gpui_kit::Window,
    view: &Entity<ShaleRootView>,
    cx: &mut gpui_kit::App,
) {
    view.update(cx, |v, cx| v.open_model_picker(target, window, cx));
    let input = view.read(cx).model_picker_input().clone();
    input.update(cx, |s, cx| s.set_value("gpt", window, cx));
    window.render_frame(cx);
    window.press("enter", cx);
}

type Choice = fn(&mut gpui_kit::Window, &Entity<ShaleRootView>, &mut gpui_kit::App);

/// Every place where the user can choose a preset or a model.
const CHOICES: [(&str, Choice); 9] = [
    ("preset shortcut", |window, _, cx| {
        let slot = shipped_openai_preset().hotkey_slot.expect("shortcut");
        window.press(&mod_shortcut(&slot.to_string()), cx);
    }),
    ("preset on the start page", |window, _, cx| {
        let id = shipped_openai_preset().id.as_uuid().as_u128() as usize;
        window.click(("empty-preset", id), cx);
    }),
    ("preset in the palette", |window, view, cx| {
        let query = format!("Preset: {}", shipped_openai_preset().name);
        run_palette_entry(&query, window, view, cx);
    }),
    ("preset in Settings", |window, view, cx| {
        view.update(cx, |v, cx| {
            v.state_mut().mode = AppMode::Settings;
            v.state_mut().settings_tab = SettingsTab::Presets;
            cx.notify();
        });
        window.render_frame(cx);
        let id = shipped_openai_preset().id.as_uuid().as_u128() as usize;
        scroll_settings_until_visible(window, ("settings-select-preset", id), cx);
        window.click(("settings-select-preset", id), cx);
    }),
    ("model in the composer", |window, view, cx| {
        let target = shale_ui::state::ModelPickerTarget::ActiveChat;
        pick_first_gpt_model(target, window, view, cx);
    }),
    ("model in the palette", |window, view, cx| {
        run_palette_entry("Model: GPT", window, view, cx);
    }),
    ("model in Quick Ask", |window, view, cx| {
        if !view.read(cx).state().quick_ask_open {
            window.click("titlebar-quick-ask", cx);
        }
        window.render_frame(cx);
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        window.click("quick-ask-model-option-0", cx);
    }),
    ("model of an Arena column", |window, view, cx| {
        window.click("mode-arena", cx);
        let target = shale_ui::state::ModelPickerTarget::ArenaSlot(0);
        pick_first_gpt_model(target, window, view, cx);
    }),
    ("another Arena column", |window, _, cx| {
        window.click("mode-arena", cx);
        window.render_frame(cx);
        window.click("arena-add-column", cx);
    }),
];

#[gpui_kit::test]
fn no_choice_changes_anything_until_everything_has_arrived(cx: &mut TestAppContext) {
    let (hosted, local) = hosted_and_local_openai();
    for (place, choose) in CHOICES {
        let (handle, view, commands) = mount_loading_window(cx);
        cx.update_window(handle.into(), |_, window, cx| {
            for event in stored_chat_on(&local) {
                view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            }
            window.render_frame(cx);
            commands.lock().unwrap().clear();
            let selection = |cx: &gpui_kit::App| {
                let state = view.read(cx).state();
                (
                    state.to_preferences(),
                    state.active_preset_id,
                    state.quick_ask.model_id.clone(),
                    state.quick_ask.custom_model_selected,
                    state.arena_slots_customized,
                )
            };
            let before = selection(cx);
            choose(window, &view, cx);
            window.render_frame(cx);
            assert_eq!(selection(cx), before, "{place}");
            let state = view.read(cx).state();
            let mut messages = state.notifications.iter().map(|n| n.message.as_str());
            let expected = "Nothing was changed. Shale is still loading";
            assert!(
                messages.any(|m| m.starts_with(expected))
                    || state
                        .quick_ask
                        .error
                        .as_ref()
                        .is_some_and(|m| m.starts_with(expected)),
                "{place}"
            );
            // Nothing was kept for later either.
            let event = stored_providers(&[&hosted, &local]);
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
            let after_loading = selection(cx);
            assert_eq!(after_loading, before, "{place}");
            assert_eq!(
                view.read(cx).state().active_request_provider_id(),
                Ok(Some(local.id)),
                "{place}"
            );
            // The same click works now.
            choose(window, &view, cx);
            window.render_frame(cx);
            assert_ne!(selection(cx), after_loading, "{place}");
        })
        .unwrap();
    }
}

/// The shortcut of a hosted preset, then a local model in Quick Ask, then Enter, all while the
/// providers are loading in one of two windows.
#[gpui_kit::test]
fn quick_ask_keeps_its_model_when_a_preset_is_chosen_during_the_start(cx: &mut TestAppContext) {
    let (hosted, local) = hosted_and_local_openai();
    let (first, first_view, first_commands) = mount_loading_window(cx);
    let (second, second_view, second_commands) = mount_loading_window(cx);
    let slot = shipped_openai_preset().hotkey_slot.expect("shortcut");
    for (handle, view) in [(first, &first_view), (second, &second_view)] {
        cx.update_window(handle.into(), |_, window, cx| {
            for event in stored_chat_on(&local) {
                view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            }
            window.render_frame(cx);
        })
        .unwrap();
    }
    let ask = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        let input = first_view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("private question", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
    };
    cx.update_window(first.into(), |_, window, cx| {
        window.press(&mod_shortcut(&slot.to_string()), cx);
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        window.click("quick-ask-model-option-0", cx);
        window.render_frame(cx);
        ask(window, cx);
        let quick_ask = &first_view.read(cx).state().quick_ask;
        assert_eq!(quick_ask.prompt, "private question");
        assert_eq!(quick_ask.model_id, "qwen");
        let error = quick_ask.error.as_deref().unwrap_or_default();
        assert!(error.starts_with("Nothing was sent."), "{error}");
    })
    .unwrap();
    for (handle, view) in [(first, &first_view), (second, &second_view)] {
        cx.update_window(handle.into(), |_, window, cx| {
            let event = stored_providers(&[&hosted, &local]);
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
            let state = view.read(cx).state();
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
            assert_eq!(state.quick_ask_request_provider_id(), Ok(Some(local.id)));
            assert_eq!(state.quick_ask.model_id, "qwen");
        })
        .unwrap();
    }
    // Neither sent nor saved, in both windows.
    for commands in [&first_commands, &second_commands] {
        assert!(commands.lock().unwrap().iter().all(|c| !matches!(
            c,
            AppCommand::SavePreferences { .. }
                | AppCommand::SelectPreset { .. }
                | AppCommand::RunQuickAsk { .. }
        )));
    }
    // The next Enter goes to the local server.
    cx.update_window(first.into(), |_, window, cx| ask(window, cx))
        .unwrap();
    assert!(first_commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::RunQuickAsk { provider_id, model_id, .. }
            if *provider_id == Some(local.id) && model_id == "qwen"
    )));
}

/// A model from the palette goes to the card that its entry names, as in the model picker, so a
/// shipped preset chosen afterwards keeps that card.
#[gpui_kit::test]
fn palette_offers_a_model_once_for_each_card(cx: &mut TestAppContext) {
    let (hosted, local) = hosted_and_local_openai();
    let mut state = shale_ui::ShaleUiState::default();
    let _ = state.apply_core_event(stored_providers(&[&hosted, &local]));
    let slot = shipped_openai_preset().hotkey_slot.expect("shortcut");
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        run_palette_entry("Office Server", window, &view, cx);
        assert_eq!(view.read(cx).state().active_provider_id, Some(local.id));
        assert_eq!(
            view.read(cx).state().active_request_provider_id(),
            Ok(Some(local.id))
        );
        window.press(&mod_shortcut(&slot.to_string()), cx);
        assert_eq!(
            view.read(cx).state().active_request_provider_id(),
            Ok(Some(local.id))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn failed_save_of_a_preset_returns_the_text_to_the_editor(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let stored = state.presets.clone();
    let active_preset_id = state.active_preset_id;
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let save = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            scroll_settings_until_visible(window, "settings-save-preset-btn", cx);
            window.click("settings-save-preset-btn", cx);
            window.render_frame(cx);
            let mut commands = commands.lock().unwrap();
            let saved = commands.drain(..).find_map(|c| match c {
                AppCommand::SavePreset { preset } => Some(preset),
                _ => None,
            });
            saved.expect("saved preset")
        };
        scroll_settings_until_visible(window, "settings-edit-preset-0", cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);
        let name = view.read(cx).new_preset_name_input().clone();
        name.update(cx, |s, cx| s.set_value("A long edit", window, cx));
        let edited = save(window, cx);
        assert_eq!(name.read(cx).value().as_ref(), "");

        let fail = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            for event in [
                CoreEvent::PresetNotSaved {
                    preset: edited.clone(),
                },
                CoreEvent::PresetsUpdated {
                    presets: stored.clone(),
                    active_preset_id,
                },
            ] {
                view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            }
            window.render_frame(cx);
        };
        fail(window, cx);
        assert_eq!(name.read(cx).value().as_ref(), "A long edit");
        assert_eq!(view.read(cx).state().presets, stored);
        // Saving again sends the same preset.
        assert_eq!(save(window, cx), edited);

        // Something typed since then is not overwritten.
        name.update(cx, |s, cx| s.set_value("Another one", window, cx));
        fail(window, cx);
        assert_eq!(name.read(cx).value().as_ref(), "Another one");
    })
    .unwrap();
}

/// A window starts with defaults. Saving them for a setting that is changed before the stored
/// preferences arrive would move a chat on a local model to a hosted one.
#[gpui_kit::test]
fn setting_changed_while_loading_does_not_replace_the_stored_local_model(cx: &mut TestAppContext) {
    let local = ProviderConfig {
        base_url: "http://127.0.0.1:8000/v1".into(),
        ..ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    let (handle, view, commands) = mount_loading_window(cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("b"), cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().sidebar_collapsed,
            "the setting changed"
        );
        let saves = || {
            let commands = commands.lock().unwrap();
            let is_save = |c: &&AppCommand| matches!(c, AppCommand::SavePreferences { .. });
            commands.iter().filter(is_save).count()
        };
        assert_eq!(saves(), 0);

        let providers = stored_providers(&[&local]);
        for event in stored_chat_on(&local).into_iter().chain([providers]) {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
        }
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_request_provider_id(),
            Ok(Some(local.id))
        );
        // The same key saves again now, with the stored model.
        window.press(&mod_shortcut("b"), cx);
        assert_eq!(saves(), 1);
        let commands = commands.lock().unwrap();
        assert!(commands.iter().any(|c| matches!(
            c,
            AppCommand::SavePreferences { preferences }
                if preferences.active_provider_id == Some(local.id)
        )));
    })
    .unwrap();
}
