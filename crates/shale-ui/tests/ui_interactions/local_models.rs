use super::helpers::*;
use super::*;

use shale_core::{
    DiscoveredRuntimeSummary, InstalledLocalModel, LocalModelPullOutcome, LocalModelPullProgress,
    LocalModelPullStage, ModelInfo, ProviderConfig, ProviderId,
};

fn local_state(kind: ProviderKind) -> (shale_ui::ShaleUiState, ProviderId) {
    let config = ProviderConfig::for_kind(kind);
    let provider_id = config.id;
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Providers;
    // A single card stays inside the test window.
    state.providers = vec![config];
    (state, provider_id)
}

fn installed(name: &str, in_use: bool) -> InstalledLocalModel {
    InstalledLocalModel {
        name: name.into(),
        size_bytes: Some(5_200_000_000),
        in_use: Some(in_use),
        hosted: false,
    }
}

fn label(window: &gpui_kit::Window, id: &'static str) -> String {
    window.find(id).label().expect("labelled").to_string()
}

fn take(commands: &Mutex<Vec<AppCommand>>) -> Vec<AppCommand> {
    std::mem::take(&mut *commands.lock().unwrap())
}

#[gpui_kit::test]
fn ollama_models_are_listed_on_request_and_deleted_only_after_a_question(cx: &mut TestAppContext) {
    let (state, provider_id) = local_state(ProviderKind::Ollama);
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(1400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(take(&commands).is_empty(), "opening Settings asks nothing");

        window.click("local-models-toggle-Ollama", cx);
        assert!(matches!(
            take(&commands).as_slice(),
            [AppCommand::ListLocalModels { provider_id: id }] if *id == provider_id
        ));
        let list = |models| CoreEvent::LocalModelsListed {
            provider_id,
            models,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(list(vec![installed("qwen3:8b", false)]), window, cx);
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            label(window, "local-models-row-Ollama-0"),
            "qwen3:8b, 5.2 GB"
        );

        // The first click only asks, and checks again whether the model is in use.
        window.click("local-models-delete-Ollama-0", cx);
        assert!(matches!(
            take(&commands).as_slice(),
            [AppCommand::ListLocalModels { .. }]
        ));
        view.update(cx, |v, cx| {
            v.apply_core_event(list(vec![installed("qwen3:8b", true)]), window, cx);
            cx.notify();
        });
        window.render_frame(cx);
        let question = label(window, "delete-confirm-message");
        let server = ProviderConfig::for_kind(ProviderKind::Ollama).base_url;
        assert!(
            question.contains(&format!("qwen3:8b (5.2 GB) from Ollama ({server})?")),
            "{question}"
        );
        assert!(question.contains("It is in use"), "{question}");
        assert!(question.contains("Chats that use it"), "{question}");

        // Cancel has the focus, so Enter keeps the model, as do Escape and the button.
        window.press("enter", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        window.click("local-models-delete-Ollama-0", cx);
        window.click("delete-confirm-cancel", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());

        // With the keyboard, the focus returns to the trash button.
        let on_trash_button = |window: &gpui_kit::Window| {
            window.find("local-models-delete-Ollama-0").focused() == Some(true)
        };
        for _ in 0..80 {
            if on_trash_button(window) {
                break;
            }
            window.press("tab", cx);
        }
        assert!(on_trash_button(window), "Tab reaches the trash button");
        window.press("enter", cx);
        assert!(window.try_find("shale-delete-confirm").is_some());
        window.press("escape", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(on_trash_button(window));
        assert!(
            take(&commands)
                .iter()
                .all(|command| matches!(command, AppCommand::ListLocalModels { .. }))
        );

        // Shortcuts do nothing behind the dialog, and Tab stays inside it.
        window.click("local-models-delete-Ollama-0", cx);
        window.press(&mod_shortcut("k"), cx);
        assert!(!view.read(cx).state().command_palette_open);
        window.press("tab", cx);
        window.press("tab", cx);
        window.press("tab", cx);
        window.press("enter", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(matches!(
            take(&commands).as_slice(),
            [
                AppCommand::ListLocalModels { .. },
                AppCommand::DeleteLocalModel { model, base_url, .. },
            ] if model == "qwen3:8b" && *base_url == server
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_question_closes_when_the_model_is_gone(cx: &mut TestAppContext) {
    let (state, provider_id) = local_state(ProviderKind::Ollama);
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(1400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("local-models-toggle-Ollama", cx);
        let list = |id, models, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::LocalModelsListed {
                        provider_id: id,
                        models,
                    },
                    window,
                    cx,
                );
                cx.notify();
            });
            window.render_frame(cx);
        };
        list(provider_id, vec![installed("a", false)], window, cx);
        window.click("local-models-delete-Ollama-0", cx);
        // The list of another server says nothing about this model.
        list(ProviderId::new(), Vec::new(), window, cx);
        assert!(window.try_find("shale-delete-confirm").is_some());
        list(provider_id, Vec::new(), window, cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(
            !take(&commands)
                .iter()
                .any(|command| matches!(command, AppCommand::DeleteLocalModel { .. }))
        );
        // The workspace has the focus again, so its shortcuts work.
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_question_closes_when_another_window_changes_the_address(cx: &mut TestAppContext) {
    let (state, provider_id) = local_state(ProviderKind::Ollama);
    let card = state.providers[0].clone();
    let mut other_state = shale_ui::ShaleUiState::default();
    other_state.mode = AppMode::Settings;
    other_state.settings_tab = SettingsTab::Providers;
    other_state.providers = vec![card.clone()];
    let window_size = size(px(1440.), px(1400.));
    let asking = mount_window_with_size(cx, state, window_size);
    let editing = mount_window_with_size(cx, other_state, window_size);

    // The engine sends every event to both windows.
    let broadcast = |event: CoreEvent, cx: &mut TestAppContext| {
        for (handle, view, _) in [&asking, &editing] {
            cx.update_window((*handle).into(), |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.apply_core_event(event.clone(), window, cx);
                    cx.notify();
                });
                window.render_frame(cx);
            })
            .unwrap();
        }
    };
    let saved = |base_url: &str| {
        let mut card = card.clone();
        card.base_url = base_url.into();
        CoreEvent::ProvidersUpdated {
            providers: vec![card],
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
        }
    };
    let is_asking = |cx: &mut TestAppContext| {
        cx.update_window(asking.0.into(), |_, window, _| {
            window.try_find("shale-delete-confirm").is_some()
        })
        .unwrap()
    };

    cx.update_window(asking.0.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("local-models-toggle-Ollama", cx);
    })
    .unwrap();
    broadcast(
        CoreEvent::LocalModelsListed {
            provider_id,
            models: vec![installed("qwen3:8b", false)],
        },
        cx,
    );
    cx.update_window(asking.0.into(), |_, window, cx| {
        window.click("local-models-delete-Ollama-0", cx);
    })
    .unwrap();

    // Saving something else about the card changes nothing.
    broadcast(saved(&card.base_url), cx);
    assert!(is_asking(cx));
    broadcast(saved("http://192.168.1.20:11434"), cx);
    assert!(!is_asking(cx));
    assert!(
        !take(&asking.2)
            .iter()
            .any(|command| matches!(command, AppCommand::DeleteLocalModel { .. }))
    );
}

#[gpui_kit::test]
fn a_hosted_address_has_no_model_section(cx: &mut TestAppContext) {
    let (mut state, provider_id) = local_state(ProviderKind::Ollama);
    state.providers[0].base_url = "https://ollama.com".into();
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1440.), px(1400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("local-models-Ollama").is_none());

        // A download from before the address changed can still be stopped, but not repeated.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelPullProgressed {
                    provider_id,
                    model: "qwen3:8b".into(),
                    progress: LocalModelPullProgress::default(),
                },
                window,
                cx,
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("local-models-stop-Ollama").is_some());
        assert!(window.try_find("local-models-toggle-Ollama").is_none());
        assert!(window.try_find("local-models-download-Ollama").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn ollama_download_starts_on_click_shows_progress_and_stops(cx: &mut TestAppContext) {
    let (state, provider_id) = local_state(ProviderKind::Ollama);
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(1400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("local-models-toggle-Ollama", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelsListed {
                    provider_id,
                    models: Vec::new(),
                },
                window,
                cx,
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("local-models-empty-Ollama").is_some());
        let note = label(window, "local-models-note-Ollama");
        assert!(note.contains("free disk space"), "{note}");

        window.click("local-models-name-Ollama", cx);
        window.input("qwen3:8b", cx);
        window.render_frame(cx);
        take(&commands);
        window.click("local-models-download-Ollama", cx);
        assert!(matches!(
            take(&commands).as_slice(),
            [AppCommand::PullLocalModel { model, base_url, .. }]
                if model == "qwen3:8b"
                    && *base_url == ProviderConfig::for_kind(ProviderKind::Ollama).base_url
        ));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelPullProgressed {
                    provider_id,
                    model: "qwen3:8b".into(),
                    progress: LocalModelPullProgress {
                        stage: LocalModelPullStage::Downloading,
                        completed_bytes: 1_300_000_000,
                        total_bytes: Some(5_200_000_000),
                    },
                },
                window,
                cx,
            );
            cx.notify();
        });
        // Closing the section must not hide a running download.
        window.render_frame(cx);
        window.click("local-models-toggle-Ollama", cx);
        window.render_frame(cx);
        assert_eq!(
            label(window, "local-models-status-Ollama"),
            "1.3 GB of 5.2 GB (25%)"
        );
        window.click("local-models-stop-Ollama", cx);
        assert!(matches!(
            take(&commands).as_slice(),
            [AppCommand::StopLocalModelPull { .. }]
        ));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelPullEnded {
                    provider_id,
                    model: "qwen3:8b".into(),
                    outcome: LocalModelPullOutcome::Stopped,
                },
                window,
                cx,
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("local-models-status-Ollama").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn lm_studio_says_what_has_to_be_done_in_its_own_app(cx: &mut TestAppContext) {
    let (state, provider_id) = local_state(ProviderKind::LmStudio);
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1440.), px(1400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("local-models-toggle-LM Studio", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalModelsListed {
                    provider_id,
                    models: vec![installed("google/gemma", true)],
                },
                window,
                cx,
            );
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            label(window, "local-models-row-LM Studio-0"),
            "google/gemma, 5.2 GB · In use"
        );
        assert!(window.try_find("local-models-delete-LM Studio-0").is_none());
        let note = label(window, "local-models-note-LM Studio");
        assert!(note.contains("only work in LM Studio itself"), "{note}");
    })
    .unwrap();
}

#[test]
fn model_picker_follows_the_installed_models() {
    let (mut state, provider_id) = local_state(ProviderKind::Ollama);
    let model = |id: &str| ModelInfo {
        id: id.into(),
        display_name: id.into(),
        provider_kind: ProviderKind::Ollama,
        context_window: 8_192,
        max_output_tokens: 0,
        supports_vision: None,
        supports_tools: false,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    };
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![model("old:latest")],
            detected_server: None,
        }],
    });
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(provider_id),
        provider: ProviderKind::Ollama,
        models: vec![model("new-a:latest"), model("new-b:latest")],
    });
    let ids: Vec<String> = state
        .model_picker_options()
        .into_iter()
        .filter(|option| option.provider == ProviderKind::Ollama)
        .map(|option| option.model_id)
        .collect();
    assert_eq!(ids, ["new-a:latest", "new-b:latest"]);
    let config = state.providers[0].clone();
    assert_eq!(state.provider_status_badge(&config), "Local · 2 models");
}
