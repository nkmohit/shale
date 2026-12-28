use super::helpers::*;
use super::*;

/// The button is at the end of the page, below the edge of the test window.
fn scroll_to_update_button(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.render_frame(cx);
    window.scroll(
        "settings-content-pane",
        gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-5000.))),
        cx,
    );
    window.render_frame(cx);
}

#[gpui_kit::test]
fn settings_tab_switching_and_masked_api_key_save_clears_plaintext(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);

        // Switch across Providers, MCP, Appearance, UsageCost
        window.click("settings-nav-Providers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);
        window.click("settings-nav-MCP Servers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Mcp);
        window.click("settings-nav-Appearance", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);
        window.click("settings-nav-Usage & Cost", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::UsageCost);
        window.click("settings-nav-Providers", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);

        // Type synthetic API key into masked Anthropic key InputState and click Save
        let key_input = view
            .read(cx)
            .provider_key_input(ProviderKind::Anthropic)
            .expect("Anthropic key input")
            .clone();
        key_input.update(cx, |s, cx| {
            s.set_value("sk-ant-synthetic-test-key-0001", window, cx);
        });
        window.render_frame(cx);

        window.click("provider-save-Anthropic", cx);

        // Plaintext MUST be immediately cleared from InputState after SaveApiKey emission!
        assert!(
            key_input.read(cx).value().is_empty(),
            "API key plaintext must be cleared immediately after save"
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SaveApiKey {
            provider: ProviderKind::Anthropic,
            ..
        }
    )));
}

/// Issue #568: a server whose cost is unknown says so, and the user can set a price. The price
/// does not follow the card to another address.
#[gpui_kit::test]
fn price_of_a_gateway_can_be_set_and_is_dropped_with_its_address(cx: &mut TestAppContext) {
    let gateway = shale_core::ProviderConfig {
        display_name: "Gateway".into(),
        base_url: "http://127.0.0.1:4000/v1".into(),
        keychain_account: "provider:litellm".into(),
        ..shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible)
    };
    let mut state = shale_ui::ShaleUiState::default();
    let index = state.providers.len();
    state.providers.push(gateway.clone());
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(3000.)));
    let id = |part: &str| gpui_kit::SharedString::from(format!("provider-{part}-Gateway-{index}"));
    let sent_prices = || -> Vec<(String, Option<shale_core::ModelPricing>)> {
        let mut commands = commands.lock().unwrap();
        commands
            .drain(..)
            .filter_map(|command| match command {
                AppCommand::SetProviderPrice {
                    provider_id,
                    base_url,
                    rates,
                } if provider_id == gateway.id => Some((base_url, rates)),
                _ => None,
            })
            .collect()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        assert!(
            window
                .find(id("cost"))
                .label()
                .is_some_and(|text| text.starts_with("Cost unknown"))
        );
        // Saving without a price sends none.
        window.click(id("save"), cx);
        assert!(sent_prices().is_empty());

        let [input, output] = view
            .read(cx)
            .provider_price_inputs_by_id(gateway.id)
            .expect("price inputs")
            .clone();
        input.update(cx, |s, cx| s.set_value("1.5", window, cx));
        window.render_frame(cx);
        window.click(id("save"), cx);
        assert!(sent_prices().is_empty(), "half a price is not saved");

        output.update(cx, |s, cx| s.set_value("6", window, cx));
        window.render_frame(cx);
        window.click(id("save"), cx);
        let rates = shale_core::ModelPricing::new(1.5, 6.0);
        assert_eq!(sent_prices(), [(gateway.base_url.clone(), Some(rates))]);

        let price = shale_core::ProviderPrice {
            provider_id: gateway.id,
            base_url: gateway.base_url.clone(),
            rates,
        };
        view.update(cx, |view, cx| {
            let preferences = shale_core::AppPreferences {
                provider_prices: vec![price],
                ..view.state().to_preferences()
            };
            view.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
        });
        window.render_frame(cx);
        assert!(
            window
                .find(id("cost"))
                .label()
                .is_some_and(|text| text.starts_with("Your price"))
        );

        let url = view
            .read(cx)
            .provider_url_input_by_id(gateway.id)
            .expect("URL input")
            .clone();
        let new_url = "https://openrouter.ai/api/v1";
        url.update(cx, |s, cx| s.set_value(new_url, window, cx));
        window.render_frame(cx);
        window.click(id("save"), cx);
        assert_eq!(sent_prices(), [(new_url.to_owned(), None)]);
    })
    .unwrap();
}

/// The address of a built-in card arrives after the preferences at startup and in every further
/// window, and the other way round if another window saves address and price together. The form
/// must show the saved price in both cases, or the next Save would delete it.
#[gpui_kit::test]
fn saved_price_survives_a_restart_and_a_second_window(cx: &mut TestAppContext) {
    let built_in = shale_core::ProviderConfig::default_configs();
    let index = built_in
        .iter()
        .position(|card| card.kind == ProviderKind::OpenAiCompatible)
        .expect("general card");
    let card_id = built_in[index].id;
    let save_button = gpui_kit::SharedString::from(format!(
        "provider-save-{}-{index}",
        built_in[index].display_name
    ));
    let mut saved_cards = built_in;
    saved_cards[index].base_url = "http://127.0.0.1:4000/v1".into();
    let price = shale_core::ProviderPrice {
        provider_id: card_id,
        base_url: saved_cards[index].base_url.clone(),
        rates: shale_core::ModelPricing::new(1.0, 2.0),
    };

    for preferences_first in [true, false] {
        let state = shale_ui::ShaleUiState::default();
        assert!(state.providers[index].base_url.is_empty());
        let (handle, view, commands) =
            mount_window_with_size(cx, state, size(px(1440.), px(3000.)));
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("sidebar-settings", cx);
            window.click("settings-nav-Providers", cx);
            let providers_updated = || CoreEvent::ProvidersUpdated {
                providers: saved_cards.clone(),
                configured_keys: Vec::new(),
                configured_provider_ids: Vec::new(),
                session_only_provider_ids: Vec::new(),
            };
            let shown = |cx: &gpui_kit::App| {
                view.read(cx)
                    .provider_price_inputs_by_id(card_id)
                    .expect("price inputs")
                    .each_ref()
                    .map(|input| input.read(cx).value().to_string())
            };
            view.update(cx, |view, cx| {
                let preferences = CoreEvent::PreferencesLoaded {
                    preferences: shale_core::AppPreferences {
                        provider_prices: vec![price.clone()],
                        ..view.state().to_preferences()
                    },
                };
                let mut events = [preferences, providers_updated()];
                if !preferences_first {
                    events.reverse();
                }
                for event in events {
                    view.apply_core_event(event, window, cx);
                }
            });
            window.render_frame(cx);
            assert_eq!(shown(cx), ["1", "2"], "{preferences_first}");

            commands.lock().unwrap().clear();
            window.click(save_button.clone(), cx);
            let sent = commands.lock().unwrap();
            assert!(!sent.is_empty(), "Save must send the card");
            assert!(
                !sent
                    .iter()
                    .any(|command| matches!(command, AppCommand::SetProviderPrice { .. })),
                "{sent:?}"
            );
            drop(sent);

            // The cards are sent again for many reasons. That must not undo what the user types.
            let [input, _] = view
                .read(cx)
                .provider_price_inputs_by_id(card_id)
                .expect("price inputs")
                .clone();
            input.update(cx, |s, cx| s.set_value("7", window, cx));
            view.update(cx, |view, cx| {
                view.apply_core_event(providers_updated(), window, cx);
            });
            assert_eq!(shown(cx), ["7", "2"]);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn second_card_of_a_built_in_kind_saves_its_own_key_and_can_be_removed(cx: &mut TestAppContext) {
    for kind in [
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Google,
        ProviderKind::OpenRouter,
    ] {
        let mut state = shale_ui::ShaleUiState::default();
        let imported = shale_core::ProviderConfig {
            id: shale_core::ProviderId::new(),
            kind,
            display_name: "Gateway".into(),
            base_url: "https://llm.example.com/v1".into(),
            enabled: true,
            keychain_account: "endpoint:imported".into(),
        };
        let index = state.providers.len();
        state.providers.push(imported.clone());
        // Only the built-in provider of this kind has a key.
        state.configured_keys = vec![kind];
        // Tall enough to show every card.
        let (handle, view, commands) =
            mount_window_with_size(cx, state, size(px(1440.), px(3000.)));
        let id =
            |part: &str| gpui_kit::SharedString::from(format!("provider-{part}-Gateway-{index}"));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("sidebar-settings", cx);
            window.click("settings-nav-Providers", cx);
            assert!(!view.read(cx).state().is_provider_configured(&imported));
            // The user can see where the key will be sent.
            assert!(window.try_find(id("url")).is_some());
            let built_in_url = format!("provider-url-{}", kind.display_name());
            assert!(
                window
                    .try_find(gpui_kit::SharedString::from(built_in_url))
                    .is_none()
            );

            let key_input = view
                .read(cx)
                .provider_key_input_by_id(imported.id)
                .expect("key input")
                .clone();
            key_input.update(cx, |s, cx| s.set_value("gateway-key", window, cx));
            window.render_frame(cx);
            window.click(id("save"), cx);
            assert!(view.read(cx).state().is_provider_configured(&imported));
            window.click(id("delete-config"), cx);
            window.click("delete-confirm-accept", cx);
        })
        .unwrap();

        let commands = commands.lock().unwrap();
        assert!(
            commands.iter().any(|command| matches!(
                command,
                AppCommand::SaveApiKey { provider_id, account, .. }
                    if *provider_id == Some(imported.id) && *account == imported.keychain_account
            )),
            "{kind:?}"
        );
        assert!(
            commands.iter().any(|command| matches!(
                command,
                AppCommand::DeleteProviderConfig { provider_id } if *provider_id == imported.id
            )),
            "{kind:?}"
        );
    }
}

#[gpui_kit::test]
fn provider_url_sync_preset_sliders_ollama_detection_and_theme_bootstrap(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Default state starts with local_ollama_detected = false (#29)
        assert!(!view.read(cx).state().local_ollama_detected);

        // Provider inputs exist only once the Providers tab has been opened.
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        assert!(
            view.read(cx)
                .provider_url_input(ProviderKind::Ollama)
                .is_some()
        );

        // ProvidersUpdated syncs custom Ollama base URL into provider_url_inputs (#29)
        let mut custom_providers = shale_core::ProviderConfig::default_configs();
        if let Some(ol) = custom_providers
            .iter_mut()
            .find(|p| p.kind == ProviderKind::Ollama)
        {
            ol.base_url = "http://127.0.0.1:22434".into();
        }
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers: custom_providers,
                    configured_keys: vec![],
                    configured_provider_ids: vec![],
                    session_only_provider_ids: Vec::new(),
                },
                window,
                cx,
            );
        });
        let url_val = view
            .read(cx)
            .provider_url_input(ProviderKind::Ollama)
            .expect("ollama url input")
            .read(cx)
            .value()
            .to_string();
        assert_eq!(url_val, "http://127.0.0.1:22434");
        window.click("mode-chat", cx);

        // ModelsUpdated alone (e.g. startup fallback catalog) must NOT flip local_ollama_detected (#150)
        let ollama_model = shale_core::ModelInfo {
            id: "llama3.3:70b".into(),
            display_name: "Llama 3.3 70B".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 131_072,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: ProviderKind::Ollama,
                    models: vec![ollama_model.clone()],
                },
                window,
                cx,
            );
        });
        assert!(!view.read(cx).state().local_ollama_detected);

        // Only a real LocalRuntimesDiscovered probe result flips local_ollama_detected to true
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "ollama".into(),
                        display_name: "Ollama".into(),
                        kind: ProviderKind::Ollama,
                        base_url: "http://127.0.0.1:22434".into(),
                        online: true,
                        models: vec![ollama_model],
                        detected_server: Some("Ollama".into()),
                    }],
                },
                window,
                cx,
            );
        });
        assert!(view.read(cx).state().local_ollama_detected);

        // Hotkey preset selection syncs temp_slider, top_p_slider, and max_tokens_input (#29)
        window.press(&mod_shortcut("2"), cx);
        let expected_temp = view
            .read(cx)
            .state()
            .model_params
            .temperature
            .unwrap_or(0.7);
        let slider_temp = view.read(cx).temp_slider().read(cx).value().end();
        assert!((slider_temp - expected_temp).abs() < 0.01);

        // Bootstrap ThemesImported must NOT clobber the active theme (#29)
        let active_before = view.read(cx).state().active_theme_name.clone();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ThemesImported {
                    themes: vec![shale_core::ShaleThemeTokens::gruvbox_dark()],
                },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().active_theme_name, active_before);
        assert_eq!(view.read(cx).state().custom_themes.len(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_citation_paths_and_folder_names_keep_the_line_range_visible(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    for cite in state.message_citations.values_mut().flatten() {
        cite.path = format!("{}/thread.rs", "deeply-nested-directory/".repeat(8));
        cite.folder_name = format!("{}/docs", "long-project-name-".repeat(8));
    }
    // Narrow, but tall enough to show the whole cited message.
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(900.), px(2000.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(0.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        window.click("citation-pill-1", cx);

        for container_id in ["citation-pill-1", "sources-drawer-panel"] {
            let container = window.find(container_id).bounds();
            let lines = window
                .within(container_id)
                .find(("citation-lines", 1_usize))
                .bounds();
            assert!(
                lines.size.width > px(0.)
                    && lines.left() >= container.left()
                    && lines.right() <= container.right(),
                "{container_id}: line range {lines:?} is cut off by {container:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn local_citation_row_opens_reveals_copies_and_supports_enter(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.knowledge_folders[0].path = "/workspace/docs".into();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(220.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        window.click("citation-pill-1", cx);
        window.render_frame(cx);

        let citation_ix = (shale_core::KnowledgeCitation::MAX_INDEX + 1) + 1;
        let open_id = ("citation-open", citation_ix);
        let reveal_id = ("citation-reveal", citation_ix);
        let copy_id = ("citation-copy-path", citation_ix);

        window.click(open_id, cx);
        let mut reached = false;
        for _ in 0..200 {
            window.press("tab", cx);
            if window.try_find(open_id).and_then(|node| node.focused()) == Some(true) {
                reached = true;
                break;
            }
        }
        assert!(reached, "citation-open should be reachable with Tab");
        window.press("enter", cx);
        window.click(reveal_id, cx);
        window.click(copy_id, cx);
        window.render_frame(cx);
    })
    .unwrap();

    let emitted: Vec<_> = commands
        .lock()
        .expect("commands lock")
        .iter()
        .map(|cmd| match cmd {
            AppCommand::OpenKnowledgeSource {
                folder_id,
                relative_path,
                line,
            } => (
                "open",
                folder_id.clone(),
                relative_path.clone(),
                Some(*line),
            ),
            AppCommand::RevealKnowledgeSource {
                folder_id,
                relative_path,
            } => ("reveal", folder_id.clone(), relative_path.clone(), None),
            other => panic!("unexpected command: {other:?}"),
        })
        .collect();
    assert_eq!(
        emitted,
        vec![
            (
                "open",
                "demo-docs".to_owned(),
                "architecture.md".to_owned(),
                Some(112),
            ),
            (
                "open",
                "demo-docs".to_owned(),
                "architecture.md".to_owned(),
                Some(112),
            ),
            (
                "reveal",
                "demo-docs".to_owned(),
                "architecture.md".to_owned(),
                None,
            ),
        ]
    );
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("/workspace/docs/architecture.md"));
}

#[gpui_kit::test]
fn knowledge_sources_drawer_provider_presets_update_check_and_copy_plain(cx: &mut TestAppContext) {
    // Plain-text Markdown stripper verification
    let plain = shale_ui::strip_markdown_plain("### Heading\n> **Bold** `code` text");
    assert_eq!(plain, "Heading\nBold code text");

    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(220.),
                },
                cx,
            );
        });
        window.render_frame(cx);

        // Clicking `[1]` citation pill expands Sources (2) drawer
        assert!(window.try_find("sources-drawer-panel").is_none());
        assert_eq!(
            window.find("citation-pill-1").label(),
            Some("Citation [1] crates/shale-ui/src/views/thread.rs:44-78, shale")
        );
        window.click("citation-pill-1", cx);
        assert!(window.try_find("sources-drawer-panel").is_some());

        // Clicking Sources toggle collapses it cleanly
        window.click("sources-drawer-toggle", cx);
        assert!(window.try_find("sources-drawer-panel").is_none());

        // Settings -> Providers quick-add Groq preset installs a dedicated Groq provider card
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        window.click("provider-preset-groq", cx);
        let groq_cfg = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.base_url == "https://api.groq.com/openai/v1")
            .expect("groq provider card installed")
            .clone();
        let groq_url = view
            .read(cx)
            .provider_url_input_by_id(groq_cfg.id)
            .expect("groq url input")
            .read(cx)
            .value()
            .to_string();
        assert_eq!(groq_url, "https://api.groq.com/openai/v1");

        // Settings -> General manual privacy-first Check for updates emits CheckForUpdates and renders UpdateCheckCompleted
        window.click("settings-nav-General", cx);
        scroll_to_update_button(window, cx);
        window.click("settings-check-updates-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpToDate {
                        current_version: "0.1.0".into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .update_check_status
                .as_deref()
                .is_some_and(|s| s.contains("up to date"))
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::InstallProviderPreset { preset_id } if preset_id == "groq"
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CheckForUpdates))
    );
}

/// Until the engine sends the stored preferences, a window shows defaults. It must send only
/// what the user changed, because the rest would overwrite the stored settings.
#[gpui_kit::test]
fn preferences_changed_before_hydration_are_sent_as_single_changes(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.multi_window_scoped = true;
    state.preferences_hydrated = false;
    // What the demo state itself differs in is not a change made by the user.
    state.preference_states_before_hydration = vec![state.to_preferences()];
    let (handle, view, commands) = mount_state(cx, state, size(px(1440.), px(900.)));
    let original = shale_core::AppPreferences {
        monthly_budget_usd: 500.0,
        confirm_over_budget_send: true,
        sidebar_collapsed: true,
        always_allow_tools: vec!["s::t".into()],
        ..shale_core::AppPreferences::default()
    };
    // The commands are applied to these, as the engine does with the stored preferences.
    let mut stored = original.clone();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-sidebar", cx);
        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Usage & Cost", cx);
        window.click("cost-threshold-90", cx);
        // The engine refused all of them, so the user makes the last change again.
        window.click("cost-threshold-90", cx);

        let mut changes = Vec::new();
        for command in commands.lock().unwrap().drain(..) {
            match command {
                AppCommand::SavePreferenceChanges { states } => changes.push(states),
                AppCommand::SavePreferences { .. } | AppCommand::UpdateMonthlyBudget { .. } => {
                    panic!("defaults must not be sent as the user's settings")
                }
                _ => {}
            }
        }
        assert_eq!(changes.len(), 4);
        // Only the last command is applied, twice, because repeating it must do no harm.
        let last = changes.last().unwrap();
        for step in last.windows(2).chain(last.windows(2)) {
            stored.apply_changes(&step[0], &step[1]);
        }
        assert_eq!(
            stored,
            shale_core::AppPreferences {
                budget_warning_pct: 90.0,
                // Toggling back is a change too, although it ends at the default.
                sidebar_collapsed: false,
                ..original.clone()
            }
        );

        view.update(cx, |view, cx| {
            view.apply_core_event(
                shale_core::CoreEvent::PreferencesLoaded {
                    preferences: stored.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("cost-threshold-75", cx);
        assert!(commands.lock().unwrap().iter().any(|command| matches!(
            command,
            AppCommand::UpdateMonthlyBudget { monthly_budget_usd, confirm_over_budget: Some(true), .. }
                if (monthly_budget_usd - 500.0).abs() < 1e-9
        )));
    })
    .unwrap();
}

/// "Budget updated" is shown once the engine confirms the save. After a refused save the window
/// shows the stored budget, and the same change can be made again.
#[gpui_kit::test]
fn budget_is_reported_as_updated_only_after_the_save_was_confirmed(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.multi_window_scoped = true;
    let (handle, view, commands) = mount_window(cx, state);
    let with_budget = |monthly_budget_usd| shale_core::AppPreferences {
        monthly_budget_usd,
        ..shale_core::AppPreferences::default()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let send = |event: shale_core::CoreEvent,
                    window: &mut gpui_kit::Window,
                    cx: &mut gpui_kit::App| {
            view.update(cx, |view, cx| view.apply_core_event(event, window, cx));
            window.render_frame(cx);
        };
        let loaded = |budget| shale_core::CoreEvent::PreferencesLoaded {
            preferences: with_budget(budget),
        };
        let reported = |cx: &gpui_kit::App| {
            let state = view.read(cx).state();
            state
                .notifications
                .iter()
                .any(|toast| toast.title == "Budget updated")
        };
        window.render_frame(cx);
        send(loaded(300.0), window, cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Usage & Cost", cx);
        window.render_frame(cx);
        let budget_input = view.read(cx).monthly_budget_input().clone();
        let save_600 = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            commands.lock().unwrap().clear();
            budget_input.update(cx, |input, cx| input.set_value("600", window, cx));
            window.render_frame(cx);
            window.click("cost-monthly-budget-save", cx);
            window.render_frame(cx);
            commands.lock().unwrap().iter().any(|command| {
                matches!(
                    command,
                    AppCommand::UpdateMonthlyBudget { monthly_budget_usd, .. }
                        if (monthly_budget_usd - 600.0).abs() < 1e-9
                )
            })
        };

        // Refused: the engine answers with the stored budget.
        assert!(save_600(window, cx));
        assert!(!reported(cx));
        send(shale_core::CoreEvent::PreferencesNotSaved, window, cx);
        send(loaded(300.0), window, cx);
        assert!(!reported(cx));
        assert_eq!(budget_input.read(cx).value().as_ref(), "300.00");

        // Repeated: settings sent before the save do not confirm it.
        assert!(save_600(window, cx));
        send(loaded(300.0), window, cx);
        assert!(!reported(cx));
        send(loaded(600.0), window, cx);
        assert!(reported(cx));
    })
    .unwrap();
}

#[gpui_kit::test]
fn persisted_preferences_emit_save_and_hydrate_without_feedback_loop(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Mutate theme, font size, sidebar collapse, RAG toggle, send mode, and monthly budget
        window.click("toggle-theme", cx);
        window.click("toggle-sidebar", cx);
        window.click("toggle-sidebar", cx);
        window.click("composer-knowledge-toggle", cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.click("font-size-16", cx);
        window.click("send-mode-mod-enter", cx);
        window.click("general-response-wait-10", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences, .. })
                if preferences.response_header_timeout_secs == 600
        ));
        scroll_to_update_button(window, cx);
        window.click("general-max-tool-rounds-25", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences, .. })
                if preferences.max_tool_rounds == 25
        ));
        window.click("general-max-tool-rounds-inc", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences, .. })
                if preferences.max_tool_rounds == 26
        ));
        window.click("general-max-tool-rounds-dec", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences, .. })
                if preferences.max_tool_rounds == 25
        ));
        window.click("general-max-tool-rounds-100", cx);
        assert_eq!(
            window.find("general-max-tool-rounds-inc").disabled(),
            Some(true)
        );
        assert_ne!(
            window.find("general-max-tool-rounds-dec").disabled(),
            Some(true)
        );
        window.click("settings-nav-Usage & Cost", cx);
        let budget_input = view.read(cx).monthly_budget_input().clone();
        budget_input.update(cx, |s, cx| s.set_value("75.00", window, cx));
        window.render_frame(cx);
        window.click("cost-monthly-budget-save", cx);

        let before_hydrate_saves = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::SavePreferences { .. }))
            .count();
        assert!(
            before_hydrate_saves >= 5,
            "expected >= 5 SavePreferences emissions across user mutations, got {before_hydrate_saves}"
        );

        // Hydrate from CoreEvent::PreferencesLoaded: updates live theme, font scale, send mode, budget WITHOUT emitting SavePreferences loop!
        let loaded = shale_core::AppPreferences {
            active_theme_name: "Tokyo Night".into(),
            is_dark: true,
            ui_font_scale: 15.0 / 14.0,
            send_mode: shale_core::SendMode::EnterSends,
            compact_density: true,
            monthly_budget_usd: 120.0,
            response_header_timeout_secs: 1800,
            max_tool_rounds: 1,
            knowledge_rag_enabled: false,
            ..Default::default()
        };

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: loaded,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().active_theme_name, "Tokyo Night");
        assert!(view.read(cx).state().compact_density);
        assert_eq!(view.read(cx).state().response_header_timeout_secs, 1800);
        assert_eq!(view.read(cx).state().max_tool_rounds, 1);
        window.click("settings-nav-General", cx);
        scroll_to_update_button(window, cx);
        assert_eq!(
            window.find("general-max-tool-rounds-dec").disabled(),
            Some(true)
        );
        assert_ne!(
            window.find("general-max-tool-rounds-inc").disabled(),
            Some(true)
        );
        assert!(!view.read(cx).state().knowledge_rag_enabled);
        assert_eq!(view.read(cx).state().send_mode, shale_core::SendMode::EnterSends);
        assert!((view.read(cx).state().monthly_budget_usd - 120.0).abs() < 1e-6);
        assert!((f32::from(cx.theme().font_size) - 15.0).abs() < 0.1);

        let after_hydrate_saves = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::SavePreferences { .. }))
            .count();
        assert_eq!(
            after_hydrate_saves, before_hydrate_saves,
            "PreferencesLoaded hydration must not re-emit SavePreferences"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn multi_instance_provider_presets_local_discovery_and_provider_crud(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);

        // Install BOTH Groq and DeepSeek simultaneously as independent ProviderId instances
        window.click("provider-preset-groq", cx);
        window.click("provider-preset-deepseek", cx);

        let groq_id = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.display_name == "Groq")
            .expect("Groq installed")
            .id;
        let deepseek_id = view
            .read(cx)
            .state()
            .providers
            .iter()
            .find(|c| c.display_name == "DeepSeek")
            .expect("DeepSeek installed")
            .id;
        assert_ne!(groq_id, deepseek_id);

        // Groq and DeepSeek have independent URL and API key inputs keyed by ProviderId
        assert_eq!(
            view.read(cx)
                .provider_url_input_by_id(groq_id)
                .unwrap()
                .read(cx)
                .value()
                .as_ref(),
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(
            view.read(cx)
                .provider_url_input_by_id(deepseek_id)
                .unwrap()
                .read(cx)
                .value()
                .as_ref(),
            "https://api.deepseek.com/v1"
        );

        // Save key ONLY for Groq -> Groq configured, DeepSeek stays unconfigured
        let groq_idx = view
            .read(cx)
            .state()
            .providers
            .iter()
            .position(|c| c.id == groq_id)
            .unwrap();
        let groq_key = view
            .read(cx)
            .provider_key_input_by_id(groq_id)
            .unwrap()
            .clone();
        groq_key.update(cx, |s, cx| s.set_value("gsk-synthetic-test-01", window, cx));
        window.render_frame(cx);
        window.click(
            gpui_kit::SharedString::from(format!("provider-save-Groq-{groq_idx}")),
            cx,
        );

        assert!(
            view.read(cx).state().is_provider_configured(
                view.read(cx)
                    .state()
                    .providers
                    .iter()
                    .find(|c| c.id == groq_id)
                    .unwrap()
            )
        );
        assert!(
            !view.read(cx).state().is_provider_configured(
                view.read(cx)
                    .state()
                    .providers
                    .iter()
                    .find(|c| c.id == deepseek_id)
                    .unwrap()
            )
        );

        // Clear Groq API key -> emits DeleteApiKey
        window.click(
            gpui_kit::SharedString::from(format!("provider-delete-key-Groq-{groq_idx}")),
            cx,
        );
        window.click("delete-confirm-accept", cx);
        // Delete DeepSeek provider config -> emits DeleteProviderConfig
        let ds_idx = view
            .read(cx)
            .state()
            .providers
            .iter()
            .position(|c| c.id == deepseek_id)
            .unwrap();
        window.click(
            gpui_kit::SharedString::from(format!("provider-delete-config-DeepSeek-{ds_idx}")),
            cx,
        );
        window.click("delete-confirm-accept", cx);

        // Trigger Local Runtime Auto-Discovery and receive discovered runtimes
        window.click("discover-local-runtimes-btn", cx);
        assert!(view.read(cx).state().local_discovery_in_progress);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "lm-studio".into(),
                        display_name: "LM Studio".into(),
                        kind: ProviderKind::LmStudio,
                        base_url: "http://127.0.0.1:1234/v1".into(),
                        online: true,
                        models: vec![],
                        detected_server: Some("LM Studio".into()),
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(!view.read(cx).state().local_discovery_in_progress);
        assert!(window.try_find("discovered-runtime-0").is_some());
        window.click("discovered-runtime-install-0", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "groq")
    ));
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "deepseek")
    ));
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::InstallProviderPreset { preset_id } if preset_id == "lm-studio")
    ));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteApiKey { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteProviderConfig { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DiscoverLocalRuntimes))
    );
}

#[gpui_kit::test]
fn knowledge_rag_universal_import_external_config_and_sanitized_export(cx: &mut TestAppContext) {
    // Unit verification of sanitized title-derived export filenames
    assert_eq!(
        shale_ui::sanitized_export_filename(
            "GPUI Virtualized Scroll & MCP Tools",
            shale_core::ExportFormat::Markdown
        ),
        "gpui-virtualized-scroll-&-mcp-tools.md"
    );
    assert_eq!(
        shale_ui::sanitized_export_filename("日本語メモ", shale_core::ExportFormat::Markdown),
        "日本語メモ.md"
    );
    assert_eq!(
        shale_ui::sanitized_export_filename("   ", shale_core::ExportFormat::Json),
        "shale-thread.json"
    );

    let mut state = demo_showcase_state();
    let mut folder = shale_core::Folder::new("Client X", 0);
    folder.instructions = Some("Private rules.".into());
    let tree = state.active_tree.as_mut().unwrap();
    tree.conversation_mut().join_folder(Some(&folder));
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        assert!(window.try_find("settings-data-view").is_some());
        // The JSON export contains the folder's text, and the card says so beforehand.
        assert!(window.try_find("settings-export-folder-notice").is_some());

        // 1. Knowledge RAG CRUD: Add, Reindex, Remove
        let kf_input = view.read(cx).knowledge_folder_input().clone();
        kf_input.update(cx, |s, cx| s.set_value("/tmp/my-docs", window, cx));
        window.render_frame(cx);
        window.click("settings-knowledge-add-btn", cx);
        window.click("settings-knowledge-reindex-0", cx);
        window.click("settings-knowledge-remove-0", cx);
        window.click("delete-confirm-accept", cx);

        // 2. Universal Auto-Import (8 formats)
        let import_input = view.read(cx).import_path_input().clone();
        import_input.update(cx, |s, cx| {
            s.set_value("/tmp/claude_export.json", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-import-auto-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ImportCompleted {
                    summary: shale_core::ImportSummary {
                        format: "Claude".into(),
                        conversations_imported: 12,
                        messages_imported: 148,
                        merged_conversations: vec![],
                        messages_merged: 0,
                        skipped: 0,
                        warnings: vec!["The chat \"A\" came with instructions.".into()],
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-import-summary").is_some());
        assert!(window.try_find("settings-import-warnings").is_some());

        // 3. External IDE / App Config Import
        let ext_input = view.read(cx).external_config_path_input().clone();
        ext_input.update(cx, |s, cx| {
            s.set_value("/tmp/claude_desktop_config.json", window, cx)
        });
        window.render_frame(cx);
        window.click("settings-import-config-btn", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ExternalConfigImported {
                    source_app: "Claude Desktop".into(),
                    mcp_servers_imported: 3,
                    providers_imported: 1,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-external-config-summary")
                .is_some()
        );

        // The notice about the folder pushes the buttons below the visible part.
        window.scroll(
            "settings-external-config-card",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-5000.))),
            cx,
        );
        window.render_frame(cx);

        // 4. Safe title-derived sanitized exports (never bare "conversation.md" / "conversation.json")
        // A double click must export once, because a second export would leave a numbered copy.
        scroll_settings_until_visible(window, "export-md-btn", cx);
        window.double_click("export-md-btn", cx);
        window.double_click("export-json-btn", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter().any(
            |c| matches!(c, AppCommand::AddKnowledgeFolder { path } if path == "/tmp/my-docs")
        )
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ReindexKnowledgeFolder { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::RemoveKnowledgeFolder { .. }))
    );
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportAuto { source_path, .. } if source_path == "/tmp/claude_export.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportExternalConfig { source_path, .. } if source_path == "/tmp/claude_desktop_config.json")));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ExportConversation { format: shale_core::ExportFormat::Markdown, destination_path, .. }
        if destination_path == "gpui-virtualized-scroll-&-mcp-tools.md"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ExportConversation { format: shale_core::ExportFormat::Json, destination_path, .. }
        if destination_path == "gpui-virtualized-scroll-&-mcp-tools.json"
    )));
    let exports = cmds
        .iter()
        .filter(|c| matches!(c, AppCommand::ExportConversation { .. }))
        .count();
    assert_eq!(exports, 2, "one export per double-clicked button");
}

#[gpui_kit::test]
fn import_that_adds_messages_to_the_open_conversation_reloads_it(cx: &mut TestAppContext) {
    let state = demo_showcase_state();
    let open_id = state.active_tree.as_ref().unwrap().conversation().id;
    let (handle, view, commands) = mount_window(cx, state);

    let mut selected_after_merging_into = |merged_id| {
        commands.lock().unwrap().clear();
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ImportCompleted {
                        summary: shale_core::ImportSummary {
                            format: "Shale JSON".into(),
                            conversations_imported: 0,
                            messages_imported: 0,
                            merged_conversations: vec![merged_id],
                            messages_merged: 2,
                            skipped: 0,
                            warnings: vec![],
                        },
                    },
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        commands.lock().unwrap().iter().any(|c| {
            matches!(c, AppCommand::SelectConversation { conversation_id } if *conversation_id == merged_id)
        })
    };

    assert!(selected_after_merging_into(open_id));
    assert!(!selected_after_merging_into(
        shale_core::ConversationId::new()
    ));
}

#[gpui_kit::test]
fn reload_after_import_keeps_the_edit_the_draft_and_a_pending_click(cx: &mut TestAppContext) {
    let state = demo_showcase_state();
    let tree = state.active_tree.clone().unwrap();
    let open_id = tree.conversation().id;
    let clicked_id = shale_core::ConversationId::new();
    let (handle, view, commands) = mount_window(cx, state);
    let merged_into_open_chat = || CoreEvent::ImportCompleted {
        summary: shale_core::ImportSummary {
            format: "Shale JSON".into(),
            conversations_imported: 0,
            messages_imported: 0,
            merged_conversations: vec![open_id],
            messages_merged: 1,
            skipped: 0,
            warnings: vec![],
        },
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        let editing_id = view.read(cx).state().editing_message_id;
        assert!(editing_id.is_some());
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("unsent edit", window, cx));

        view.update(cx, |v, cx| {
            v.apply_core_event(merged_into_open_chat(), window, cx);
            let reloaded = CoreEvent::ConversationLoaded {
                tree: Box::new(tree.clone()),
            };
            v.apply_core_event(reloaded, window, cx);
        });
        assert_eq!(view.read(cx).state().editing_message_id, editing_id);
        assert_eq!(input.read(cx).value().as_ref(), "unsent edit");

        // Another chat was clicked and is still loading: a reload would replace it.
        commands.lock().unwrap().clear();
        view.update(cx, |v, cx| {
            v.state_mut().pending_conversation_id = Some(clicked_id);
            v.apply_core_event(merged_into_open_chat(), window, cx);
        });
        assert_eq!(
            view.read(cx).state().pending_conversation_id,
            Some(clicked_id)
        );
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SelectConversation { .. }))
        );

        // An edit belongs to its chat and ends when another one opens.
        let other = shale_core::ConversationTree::new(shale_core::Conversation::new("Other"));
        view.update(cx, |v, cx| {
            v.state_mut().pending_conversation_id = Some(other.conversation().id);
            let opened = CoreEvent::ConversationLoaded {
                tree: Box::new(other),
            };
            v.apply_core_event(opened, window, cx);
        });
        assert_eq!(view.read(cx).state().editing_message_id, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn chatgpt_import_card_lists_every_warning_and_scrolls_long_lists(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    // Tall enough to show the whole import card, so the pointer can reach the list.
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(1440.), px(2400.)));

    cx.update_window(handle.into(), |_, window, cx| {
        let import_with_warnings =
            |count: usize, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                let warnings: Vec<String> = (0..count)
                    .map(|n| format!("chat {n} lost a file"))
                    .collect();
                let summary: shale_core::ImportSummary = serde_json::from_value(json!({
                    "format": "ChatGPT",
                    "conversations_imported": 1,
                    "messages_imported": 2,
                    "skipped": 0,
                    "warnings": warnings,
                }))
                .unwrap();
                view.update(cx, |v, cx| {
                    v.apply_core_event(CoreEvent::ImportCompleted { summary }, window, cx);
                });
                window.render_frame(cx);
            };

        import_with_warnings(0, window, cx);
        assert!(window.try_find("settings-import-summary").is_some());
        assert!(window.try_find("settings-import-warnings").is_none());

        // A short list is shown in full.
        import_with_warnings(2, window, cx);
        assert!(window.try_find("settings-import-warnings-scroll").is_none());
        assert_eq!(
            window
                .find("settings-import-warning-1")
                .label()
                .unwrap_or_default(),
            "chat 1 lost a file"
        );

        // A long list draws only the visible rows, and scrolling reaches the last one.
        import_with_warnings(300, window, cx);
        assert!(window.try_find("settings-import-warning-0").is_some());
        assert!(window.try_find("settings-import-warning-299").is_none());
        for _ in 0..20 {
            window.scroll(
                "settings-import-warnings-scroll",
                gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-5000.))),
                cx,
            );
        }
        assert_eq!(
            window
                .find("settings-import-warning-299")
                .label()
                .unwrap_or_default(),
            "chat 299 lost a file"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn data_settings_browse_buttons_fill_paths_from_native_pickers_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let (chat_input, config_input, export_input) = cx.update(|cx| {
        let view = view.read(cx);
        (
            view.import_path_input().clone(),
            view.external_config_path_input().clone(),
            view.export_path_input().clone(),
        )
    });
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };

    // Both imports open a single-file picker, and the chosen path lands in the matching field.
    for (button, input, path) in [
        (
            "settings-import-auto-browse-btn",
            &chat_input,
            "/tmp/picked/conversations.json",
        ),
        (
            "settings-import-config-browse-btn",
            &config_input,
            "/tmp/picked/mcp.json",
        ),
    ] {
        assert!(!cx.did_prompt_for_paths());
        click(cx, button);
        assert!(cx.did_prompt_for_paths(), "{button} must open a picker");
        cx.simulate_path_prompt_response(|options| {
            assert!(options.files && !options.directories && !options.multiple);
            Some(vec![path.into()])
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| input.read(cx).value().to_string()), path);

        // Cancelling a second prompt keeps the path that is already there.
        click(cx, button);
        cx.simulate_path_prompt_response(|_| None);
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| input.read(cx).value().to_string()), path);
    }

    // Export opens a save panel instead.
    let export_path = "/tmp/picked/thread.md";
    click(cx, "settings-export-browse-btn");
    assert!(cx.did_prompt_for_new_path());
    assert!(!cx.did_prompt_for_paths());
    cx.simulate_new_path_selection(|_| Some(export_path.into()));
    cx.run_until_parked();
    assert_eq!(
        cx.update(|cx| export_input.read(cx).value().to_string()),
        export_path
    );

    // Browsing only fills the fields. The existing buttons then submit the chosen paths.
    let is_submit = |c: &AppCommand| {
        matches!(
            c,
            AppCommand::ImportAuto { .. }
                | AppCommand::ImportExternalConfig { .. }
                | AppCommand::ExportConversation { .. }
                | AppCommand::ExportConversationToConfirmedPath { .. }
        )
    };
    assert!(!commands.lock().unwrap().iter().any(is_submit));
    click(cx, "settings-import-auto-btn");
    click(cx, "settings-import-config-btn");
    click(cx, "export-md-btn");
    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportAuto { source_path, .. } if source_path == "/tmp/picked/conversations.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ImportExternalConfig { source_path, .. } if source_path == "/tmp/picked/mcp.json")));
    assert!(cmds.iter().any(|c| matches!(c, AppCommand::ExportConversationToConfirmedPath { destination, .. } if destination.as_os_str() == export_path)));
}

/// A destination confirmed in the save panel is valid for one export of one thread. Reusing it
/// would silently replace the file that the first export wrote.
#[gpui_kit::test]
fn picked_export_destination_is_used_for_one_export_only_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let export_input = cx.update(|cx| view.read(cx).export_path_input().clone());
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    let answer_save_panel = |cx: &mut TestAppContext, path: &'static str| {
        cx.simulate_new_path_selection(|_| Some(path.into()));
        cx.run_until_parked();
    };
    let set_export_path = |cx: &mut TestAppContext, path: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            export_input.update(cx, |s, cx| s.set_value(path, window, cx));
        })
        .unwrap();
    };
    let open_thread = |cx: &mut TestAppContext, title: &str| {
        let tree = ConversationTree::new(Conversation::new(title));
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(tree),
                    },
                    window,
                    cx,
                );
                v.set_mode(AppMode::Settings, window, cx);
            });
            window.render_frame(cx);
        })
        .unwrap();
    };
    let field = |cx: &mut TestAppContext| cx.update(|cx| export_input.read(cx).value().to_string());
    let exported_paths = || -> Vec<String> {
        commands
            .lock()
            .unwrap()
            .drain(..)
            .filter_map(|c| match c {
                AppCommand::ExportConversation {
                    destination_path, ..
                } => Some(destination_path),
                AppCommand::ExportConversationToConfirmedPath { destination, .. } => {
                    Some(format!("confirmed {}", destination.display()))
                }
                _ => None,
            })
            .collect()
    };

    // The second format must not replace the file that the first one wrote.
    open_thread(cx, "Thread A");
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    click(cx, "export-md-btn");
    assert_eq!(field(cx), "");
    click(cx, "export-json-btn");
    assert_eq!(
        exported_paths(),
        ["confirmed /tmp/picked/a.md", "thread-a.json"]
    );

    // Editing a picked path does not make it reusable.
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    set_export_path(cx, "/tmp/picked/a2.md");
    click(cx, "export-md-btn");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["/tmp/picked/a2.md", "thread-a.md"]);

    // An unused destination does not carry over to another thread.
    click(cx, "settings-export-browse-btn");
    answer_save_panel(cx, "/tmp/picked/a.md");
    open_thread(cx, "Thread B");
    assert_eq!(field(cx), "");
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["thread-b.md"]);

    // Neither does one that is confirmed only after the thread changed.
    click(cx, "settings-export-browse-btn");
    open_thread(cx, "Thread C");
    answer_save_panel(cx, "/tmp/picked/b.md");
    assert_eq!(field(cx), "");
    assert!(cx.update(|cx| {
        view.read(cx)
            .state()
            .notifications
            .iter()
            .any(|n| n.title == "Export destination not used")
    }));
    click(cx, "export-md-btn");
    assert_eq!(exported_paths(), ["thread-c.md"]);

    // A path the user typed never went through the panel and stays as before.
    set_export_path(cx, "/tmp/typed/c.md");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    click(cx, "export-md-btn");
    assert_eq!(field(cx), "/tmp/typed/c.md");
    assert_eq!(exported_paths(), ["/tmp/typed/c.md"]);
}

/// The first click uses up a picked destination, so a repeated click would write the default
/// name instead and could replace a file that the user never chose.
#[gpui_kit::test]
fn repeated_export_clicks_write_the_picked_destination_only_426(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);
    let exports = || {
        let is_export = |c: &AppCommand| {
            matches!(
                c,
                AppCommand::ExportConversation { .. }
                    | AppCommand::ExportConversationToConfirmedPath { .. }
            )
        };
        let mut commands = commands.lock().unwrap();
        commands.drain(..).filter(is_export).collect::<Vec<_>>()
    };
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    // A mouse click with a chosen click count: 2 is the second click of a double click, however
    // long the interval in the system settings is.
    let click_with_count = |cx: &mut TestAppContext, id: &'static str, click_count: usize| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let position = window.find(id).bounds().center();
            let down = gpui_kit::MouseDownEvent {
                position,
                click_count,
                ..Default::default()
            };
            let up = gpui_kit::MouseUpEvent {
                position,
                click_count,
                ..Default::default()
            };
            window.dispatch_event(gpui_kit::PlatformInput::MouseDown(down), cx);
            window.render_frame(cx);
            window.dispatch_event(gpui_kit::PlatformInput::MouseUp(up), cx);
        })
        .unwrap();
    };

    for button in ["export-md-btn", "export-json-btn"] {
        // The trailing space is part of the name: without it, this is another file.
        let picked = std::path::PathBuf::from("/tmp/picked/report ");
        click(cx, "settings-export-browse-btn");
        cx.simulate_new_path_selection(|_| Some(picked.clone()));
        cx.run_until_parked();

        click(cx, button);
        // Separate clicks, as from a key press, each within the interval of the one before.
        for _ in 0..3 {
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(700));
            click(cx, button);
        }
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        click_with_count(cx, button, 2);

        let written = exports();
        assert!(
            matches!(
                written.as_slice(),
                [AppCommand::ExportConversationToConfirmedPath { destination, .. }]
                    if *destination == picked
            ),
            "{button}: {written:?}"
        );

        // A later single click is a new request.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        click_with_count(cx, button, 1);
        assert!(matches!(
            exports().as_slice(),
            [AppCommand::ExportConversation { .. }]
        ));

        // So is another path in the field, however soon the click comes.
        cx.update_window(handle.into(), |_, window, cx| {
            let input = view.read(cx).export_path_input().clone();
            input.update(cx, |s, cx| s.set_value("/tmp/pasted/b.md", window, cx));
        })
        .unwrap();
        click_with_count(cx, button, 1);
        click_with_count(cx, button, 1);
        let written = exports();
        assert!(
            matches!(
                written.as_slice(),
                [AppCommand::ExportConversation { destination_path, .. }]
                    if destination_path == "/tmp/pasted/b.md"
            ),
            "{button}: {written:?}"
        );
        cx.update_window(handle.into(), |_, window, cx| {
            let input = view.read(cx).export_path_input().clone();
            input.update(cx, |s, cx| s.set_value("", window, cx));
        })
        .unwrap();
    }
}

/// A window with the data settings open, and helpers to export to a picked file.
struct ExportWindow {
    handle: WindowHandle<Root>,
    view: Entity<ShaleRootView>,
    commands: Arc<Mutex<Vec<AppCommand>>>,
}

impl ExportWindow {
    fn open(cx: &mut TestAppContext) -> Self {
        let mut state = demo_showcase_state();
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Data;
        let (handle, view, commands) = mount_window(cx, state);
        Self {
            handle,
            view,
            commands,
        }
    }

    fn id(&self, cx: &mut TestAppContext) -> shale_core::WindowId {
        cx.update(|cx| self.view.read(cx).state().window_id)
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    }

    fn pick(&self, cx: &mut TestAppContext, path: &'static str) {
        self.click(cx, "settings-export-browse-btn");
        cx.simulate_new_path_selection(|_| Some(path.into()));
        cx.run_until_parked();
    }

    fn receive(&self, cx: &mut TestAppContext, event: CoreEvent) {
        cx.update_window(self.handle.into(), |_, window, cx| {
            self.view
                .update(cx, |v, cx| v.apply_core_event(event, window, cx));
        })
        .unwrap();
    }

    /// The request IDs of the checks sent since the last call, and the exports with their
    /// permissions. Every command must name this window.
    fn sent(&self, cx: &mut TestAppContext) -> (Vec<u64>, Vec<(String, SavePermission)>) {
        let own_id = self.id(cx);
        let (mut checks, mut exports) = (Vec::new(), Vec::new());
        for command in self.commands.lock().unwrap().drain(..) {
            match command {
                AppCommand::CheckSaveDestination {
                    window_id,
                    request_id,
                    ..
                } => {
                    assert_eq!(window_id, own_id);
                    checks.push(request_id);
                }
                AppCommand::ExportConversationToConfirmedPath {
                    window_id,
                    destination,
                    permission,
                    ..
                } => {
                    assert_eq!(window_id, own_id);
                    exports.push((destination.display().to_string(), permission));
                }
                _ => {}
            }
        }
        (checks, exports)
    }
}

/// A file as the engine reports it. Different numbers stand for different files.
fn file_identity(number: u64) -> shale_core::FileIdentity {
    shale_core::FileIdentity {
        file_id: Some((1, number)),
        size: 10,
        modified: None,
    }
}

fn existing_file_question(
    window_id: shale_core::WindowId,
    path: &str,
    existing: shale_core::FileIdentity,
) -> CoreEvent {
    CoreEvent::ExportNeedsReplaceConfirmation {
        window_id,
        conversation_id: shale_core::ConversationId::new(),
        format: shale_core::ExportFormat::Markdown,
        destination: path.into(),
        existing,
    }
}

/// An export may replace only the file that the engine saw when the save panel closed. Without
/// that answer, or with one for another panel or window, it may replace nothing.
#[gpui_kit::test]
fn picked_export_carries_what_the_engine_saw_when_the_panel_closed_426(cx: &mut TestAppContext) {
    let window = ExportWindow::open(cx);
    let own_id = window.id(cx);
    let path = "/tmp/picked/notes.v2.md";
    let replace = |number| SavePermission::Replace(file_identity(number));
    let checked = |window_id, request_id, permission| CoreEvent::SaveDestinationChecked {
        window_id,
        request_id,
        permission,
    };

    // The export comes before the answer.
    window.pick(cx, path);
    window.click(cx, "export-md-btn");
    let (checks, exports) = window.sent(cx);
    let [first] = checks[..] else {
        panic!("one check per panel: {checks:?}");
    };
    assert_eq!(exports, [(path.to_owned(), SavePermission::CreateOnly)]);

    // Late answers about the first panel, and answers for another window, change nothing.
    window.pick(cx, path);
    let (checks, _) = window.sent(cx);
    let [second] = checks[..] else {
        panic!("one check per panel: {checks:?}");
    };
    assert_ne!(first, second);
    window.receive(cx, checked(own_id, second, replace(2)));
    window.receive(cx, checked(own_id, first, replace(1)));
    window.receive(cx, checked(shale_core::WindowId::new(), second, replace(3)));
    window.click(cx, "export-md-btn");
    assert_eq!(window.sent(cx).1, [(path.to_owned(), replace(2))]);
}

/// Every export that finds another file gets its own question, in the window that sent it.
#[gpui_kit::test]
fn several_exports_at_once_each_get_their_question_426(cx: &mut TestAppContext) {
    let windows = [ExportWindow::open(cx), ExportWindow::open(cx)];
    let own_id = windows[0].id(cx);
    assert_ne!(own_id, windows[1].id(cx));

    // GPUI's own prompt would drop the first question if the second one opened over it, so the
    // second one waits.
    for (path, number) in [("/tmp/a.md", 1), ("/tmp/b.md", 2), ("/tmp/c.md", 3)] {
        for window in &windows {
            window.receive(
                cx,
                existing_file_question(own_id, path, file_identity(number)),
            );
        }
    }
    let answers = [
        ("a.md", "Cancel", None),
        (
            "b.md",
            "Replace",
            Some(SavePermission::Replace(file_identity(2))),
        ),
        ("c.md", "Keep Both", Some(SavePermission::KeepBoth)),
    ];
    for (name, answer, permission) in answers {
        let (question, detail) = cx.pending_prompt().expect("a question is open");
        assert!(question.contains(name), "{question}");
        assert!(detail.contains("/tmp"), "{detail}");
        cx.simulate_prompt_answer(answer);
        cx.run_until_parked();
        let expected = permission.map(|permission| (format!("/tmp/{name}"), permission));
        assert_eq!(windows[0].sent(cx).1, Vec::from_iter(expected));
    }
    assert!(!cx.has_pending_prompt());
    assert_eq!(windows[1].sent(cx).1, []);
}

/// In the Flatpak, the dialog returns a path of the document portal. Its folders mean nothing to
/// the user, and a numbered file next to it would never reach the host.
#[gpui_kit::test]
fn portal_destination_shows_only_its_name_and_offers_no_second_file_414(cx: &mut TestAppContext) {
    let window = ExportWindow::open(cx);
    let own_id = window.id(cx);
    let path = "/run/user/1000/doc/1a2b3c/notes.md";

    window.pick(cx, path);
    let shown = cx.update(|cx| {
        let input = window.view.read(cx).export_path_input().clone();
        input.read(cx).value().to_string()
    });
    assert_eq!(shown, "notes.md");
    window.click(cx, "export-md-btn");
    assert_eq!(
        window.sent(cx).1,
        [(path.to_owned(), SavePermission::CreateOnly)]
    );

    window.receive(cx, existing_file_question(own_id, path, file_identity(1)));
    let (_, detail) = cx.pending_prompt().expect("a question is open");
    assert!(!detail.contains("/run/"), "{detail}");
    assert!(!detail.contains("Keep Both"), "{detail}");
    cx.simulate_prompt_answer("Replace");
    cx.run_until_parked();
    assert_eq!(
        window.sent(cx).1,
        [(path.to_owned(), SavePermission::Replace(file_identity(1)))]
    );
}

/// On macOS, GPUI puts the keyboard focus on the last button that is not Cancel, so Space presses
/// it. The first button would get the Return key. Neither may be Replace.
#[gpui_kit::test]
fn no_key_that_is_pressed_by_habit_replaces_a_file_426(cx: &mut TestAppContext) {
    let window = ExportWindow::open(cx);
    let own_id = window.id(cx);
    let buttons = Arc::new(Mutex::new(Vec::new()));
    let sink = buttons.clone();
    cx.update(|cx| {
        cx.set_prompt_builder(move |level, message, detail, actions, handle, window, cx| {
            *sink.lock().unwrap() = actions.to_vec();
            gpui_kit::fallback_prompt_renderer(level, message, detail, actions, handle, window, cx)
        });
    });
    window.receive(
        cx,
        existing_file_question(own_id, "/tmp/a.md", file_identity(1)),
    );
    let buttons = buttons.lock().unwrap();
    assert!(buttons[0].is_cancel());
    let focused = buttons.iter().rev().find(|button| !button.is_cancel());
    assert_eq!(focused.unwrap().label().as_ref(), "Keep Both");
}

/// GPUI can shorten `a.md.md` to `a.md` after the macOS save panel closed, so the panel may never
/// have asked about `a.md`. A file with that name is then never replaced without a question.
#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn picked_name_that_may_be_shortened_gives_no_permission_to_replace_426(cx: &mut TestAppContext) {
    let window = ExportWindow::open(cx);
    // GPUI never changes a name into one with two dots, so the panel's own question counts.
    for (path, is_checked) in [
        ("/tmp/picked/notes.v2.md", true),
        ("/tmp/picked/notes.md", false),
    ] {
        window.pick(cx, path);
        window.click(cx, "export-md-btn");
        let (checks, exports) = window.sent(cx);
        assert_eq!(!checks.is_empty(), is_checked, "{path}");
        assert_eq!(exports, [(path.to_owned(), SavePermission::CreateOnly)]);
    }
}

/// The import fields hold text, so a path that is not text would name a missing file.
#[cfg(unix)]
#[gpui_kit::test]
fn picked_import_file_with_a_non_utf8_name_is_reported_426(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStringExt as _;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("settings-import-auto-browse-btn", cx);
    })
    .unwrap();
    let picked = std::ffi::OsString::from_vec(b"/tmp/chats\xff.json".to_vec());
    cx.simulate_path_prompt_response(|_| Some(vec![picked.into()]));
    cx.run_until_parked();
    cx.update(|cx| {
        let view = view.read(cx);
        assert_eq!(view.import_path_input().read(cx).value(), "");
        let mut notifications = view.state().notifications.iter();
        assert!(notifications.any(|n| n.title == "Cannot import this file"));
    });
}

/// A file name that is not UTF-8 cannot be shown exactly, but it must still be used exactly.
#[cfg(unix)]
#[gpui_kit::test]
fn picked_export_destination_keeps_non_utf8_bytes_426(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStringExt as _;

    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, _view, commands) = mount_window(cx, state);
    let picked = std::path::PathBuf::from(std::ffi::OsString::from_vec(
        b"/tmp/a\tb\nc\xff.md".to_vec(),
    ));
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
    };
    click(cx, "settings-export-browse-btn");
    cx.simulate_new_path_selection(|_| Some(picked.clone()));
    cx.run_until_parked();
    click(cx, "export-md-btn");
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::ExportConversationToConfirmedPath { destination, .. } if *destination == picked
    )));
}

#[gpui_kit::test]
fn settings_general_update_available_banner_and_error_status(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        scroll_to_update_button(window, cx);
        window.click("settings-check-updates-btn", cx);

        // UpdateAvailable renders dedicated banner with release tag and notes
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpdateAvailable {
                        current_version: "0.1.0".into(),
                        latest_version: "0.2.0".into(),
                        tag: "v0.2.0".into(),
                        release_url: "https://github.com/nkmohit/shale/releases/tag/v0.2.0".into(),
                        release_notes: "Native LaTeX math and Mermaid diagrams.".into(),
                        asset_name: None,
                        asset_url: None,
                        expected_sha256: None,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-update-available-banner")
                .is_some()
        );

        // Error clears release banner and displays diagnostic status
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::Error {
                        message: "offline".into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("settings-update-available-banner")
                .is_none()
        );
        assert!(
            view.read(cx)
                .state()
                .update_check_status
                .as_deref()
                .is_some_and(|s| s.contains("offline"))
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CheckForUpdates))
    );
}

#[gpui_kit::test]
fn settings_general_updates_version_link_sha256_download_and_startup_toggle(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);

    let full_sha = "a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff00";
    let release_url = "https://github.com/nkmohit/shale/releases/tag/v0.2.0";
    let asset_name = "shale-v0.2.0-x86_64.AppImage";
    let asset_url =
        "https://github.com/nkmohit/shale/releases/download/v0.2.0/shale-v0.2.0-x86_64.AppImage";

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        scroll_to_update_button(window, cx);

        // 1. Version badge renders CARGO_PKG_VERSION (matching shale_core::APP_VERSION).
        let expected_version = format!("v{}", shale_core::APP_VERSION);
        assert_eq!(
            window.find("settings-update-version").label(),
            Some(expected_version.as_str())
        );

        // 2. Opt-in startup check toggle defaults to false and persists changes.
        assert!(!view.read(cx).state().check_updates_on_startup);
        window.click("general-check-updates-on-startup", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().check_updates_on_startup);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SavePreferences { preferences, .. })
                if preferences.check_updates_on_startup
        ));

        // 3. UpdateAvailable renders Open release page, asset name, SHA-256 + Copy, Download & verify.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpdateAvailable {
                        current_version: shale_core::APP_VERSION.into(),
                        latest_version: "0.2.0".into(),
                        tag: "v0.2.0".into(),
                        release_url: release_url.into(),
                        release_notes: "Signed installer downloads.".into(),
                        asset_name: Some(asset_name.into()),
                        asset_url: Some(asset_url.into()),
                        expected_sha256: Some(full_sha.into()),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        scroll_to_update_button(window, cx);

        assert!(
            window
                .find("settings-update-asset-name")
                .label()
                .is_some_and(|label| label.contains(asset_name))
        );
        assert!(
            window
                .find("settings-update-sha256-text")
                .label()
                .is_some_and(|label| label.contains(full_sha))
        );

        // Every interactive update control must satisfy the 24px minimum pointer target.
        for id in [
            "settings-check-updates-btn",
            "settings-update-open-release-btn",
            "settings-update-copy-sha256-btn",
            "settings-update-download-btn",
        ] {
            let bounds = window.find(id).bounds();
            let w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            assert!(
                w >= 23.95 && h >= 23.95,
                "{id} pointer target too small: {w:.1}x{h:.1}"
            );
        }

        // Open release page button routes verified GitHub release URL to cx.open_url.
        window.click("settings-update-open-release-btn", cx);

        // Copy SHA-256 writes full 64-char hex digest to clipboard.
        window.click("settings-update-copy-sha256-btn", cx);
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(full_sha)
        );
    })
    .unwrap();
    assert_eq!(cx.opened_url().as_deref(), Some(release_url));

    cx.update_window(handle.into(), |_, window, cx| {
        // Download & verify emits DownloadVerifiedUpdate and switches to in-progress cancel UI.
        window.click("settings-update-download-btn", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::DownloadVerifiedUpdate {
                version,
                asset_name: name,
                asset_url: url,
                expected_sha256: sha,
            } if version == "0.2.0" && name == asset_name && url == asset_url && sha == full_sha
        )));
        assert!(
            window
                .try_find("settings-update-cancel-download-btn")
                .is_some()
        );
        window.click("settings-update-cancel-download-btn", cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::CancelUpdateDownload))
        );

        // Verifying status renders verifying copy.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateDownloadUpdated {
                    status: shale_core::UpdateDownloadStatus::Verifying {
                        version: "0.2.0".into(),
                        asset_name: asset_name.into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .find("settings-update-download-status")
                .label()
                .is_some_and(|label| label.contains("Verifying SHA-256"))
        );

        // Verified status shows Reveal file button emitting RevealVerifiedUpdate.
        let saved_path = "/tmp/shale-v0.2.0-x86_64.AppImage";
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateDownloadUpdated {
                    status: shale_core::UpdateDownloadStatus::Verified {
                        version: "0.2.0".into(),
                        asset_name: asset_name.into(),
                        file_path: saved_path.into(),
                        sha256: full_sha.into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        scroll_to_update_button(window, cx);
        assert!(
            window
                .find("settings-update-download-status")
                .label()
                .is_some_and(|label| label.contains(saved_path))
        );
        window.click("settings-update-reveal-btn", cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::RevealVerifiedUpdate { file_path } if file_path == saved_path
        )));

        // Failed mismatch status shows diagnostic and restores Download & verify button.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateDownloadUpdated {
                    status: shale_core::UpdateDownloadStatus::Failed {
                        version: "0.2.0".into(),
                        asset_name: asset_name.into(),
                        message: "SHA-256 checksum mismatch".into(),
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window
                .find("settings-update-download-status")
                .label()
                .is_some_and(|label| label.contains("SHA-256 checksum mismatch"))
        );
        assert!(window.try_find("settings-update-download-btn").is_some());

        // Non-HTTPS release_url is blocked cleanly and never opens.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::UpdateCheckCompleted {
                    status: shale_core::UpdateCheckStatus::UpdateAvailable {
                        current_version: shale_core::APP_VERSION.into(),
                        latest_version: "0.2.1".into(),
                        tag: "v0.2.1".into(),
                        release_url: "http://evil.example/release".into(),
                        release_notes: String::new(),
                        asset_name: None,
                        asset_url: None,
                        expected_sha256: None,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        scroll_to_update_button(window, cx);
        window.click("settings-update-open-release-btn", cx);
    })
    .unwrap();

    assert_eq!(
        cx.opened_url().as_deref(),
        Some(release_url),
        "unsafe http:// release_url must not replace opened_url"
    );
    let (title, _) = cx
        .pending_prompt()
        .expect("unsafe release URL must show blocked prompt");
    assert_eq!(title, "Link blocked");
    cx.simulate_prompt_answer("OK");
}

#[gpui_kit::test]
fn issue_150_honest_local_detection_session_only_badges_and_pluralization(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        // 1. Default state + static fallback ModelsUpdated must NOT show Ollama as detected.
        let fallback_ollama = shale_core::ModelInfo {
            id: "llama3.3:70b".into(),
            display_name: "Llama 3.3 70B".into(),
            provider_kind: ProviderKind::Ollama,
            context_window: 131_072,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: None,
                    provider: ProviderKind::Ollama,
                    models: vec![fallback_ollama.clone()],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(!view.read(cx).state().local_ollama_detected);
        assert!(
            window.try_find("empty-card-local-dot").is_none(),
            "offline Ollama must not render an online green dot on the empty-state card"
        );
        assert_eq!(
            window.find("empty-card-local-desc").label(),
            Some("Auto-discover Ollama, LM Studio, vLLM & llama.cpp")
        );

        // 2. Settings -> Providers must show "Local · Not detected" (never "Local · 1 models").
        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("provider-status-Ollama").label(),
            Some("Local · Not detected")
        );

        // 3. Real LocalRuntimesDiscovered with 1 online Ollama model shows exact "Local · 1 model".
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "ollama".into(),
                        display_name: "Ollama".into(),
                        kind: ProviderKind::Ollama,
                        base_url: "http://127.0.0.1:11434".into(),
                        online: true,
                        models: vec![fallback_ollama.clone()],
                        detected_server: Some("Ollama".into()),
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().local_ollama_detected);
        assert_eq!(
            window.find("provider-status-Ollama").label(),
            Some("Local · 1 model")
        );

        // Returning to empty state now shows the online dot and honest runtime count.
        window.click("mode-chat", cx);
        window.render_frame(cx);
        assert!(window.try_find("empty-card-local-dot").is_some());
        assert_eq!(
            window.find("empty-card-local-desc").label(),
            Some("1 local runtime online — ready to chat")
        );

        // 4. Volatile secret store shows "Session only" instead of "Keychain" on provider badges.
        window.click("sidebar-settings", cx);
        let custom_id = shale_core::ProviderId::new();
        let mut providers = shale_core::ProviderConfig::default_configs();
        let custom_idx = providers.len();
        providers.push(shale_core::ProviderConfig {
            id: custom_id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "OpenRouter".into(),
            base_url: "https://openrouter.ai/api/v1".into(),
            enabled: true,
            keychain_account: "provider:openrouter".into(),
        });
        let custom_models: Vec<shale_core::ModelInfo> = (1..=4)
            .map(|n| shale_core::ModelInfo {
                id: format!("model-{n}"),
                display_name: format!("Model {n}"),
                provider_kind: ProviderKind::OpenAiCompatible,
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            })
            .collect();
        let session_only_event = CoreEvent::ProvidersUpdated {
            providers: providers.clone(),
            configured_keys: vec![ProviderKind::OpenAiCompatible],
            configured_provider_ids: vec![custom_id],
            session_only_provider_ids: vec![custom_id],
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys: vec![ProviderKind::OpenAiCompatible],
                    configured_provider_ids: vec![custom_id],
                    session_only_provider_ids: Vec::new(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(custom_id),
                    provider: ProviderKind::OpenAiCompatible,
                    models: custom_models,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: true,
                    reason: Some("secret service unavailable".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let status_id =
            gpui_kit::SharedString::from(format!("provider-status-OpenRouter-{custom_idx}"));
        let storage_id =
            gpui_kit::SharedString::from(format!("provider-storage-OpenRouter-{custom_idx}"));
        assert_eq!(
            window.find(status_id.clone()).label(),
            Some("Session only · 4 models")
        );
        assert_eq!(
            window.find(storage_id.clone()).label(),
            Some("Session only")
        );

        // Switching to 1 model confirms exact singular "Session only · 1 model".
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(custom_id),
                    provider: ProviderKind::OpenAiCompatible,
                    models: vec![shale_core::ModelInfo {
                        id: "only-model".into(),
                        display_name: "Only Model".into(),
                        provider_kind: ProviderKind::OpenAiCompatible,
                        context_window: 128_000,
                        max_output_tokens: 4_096,
                        supports_vision: Some(false),
                        supports_tools: true,
                        supports_reasoning: false,
                        supports_image_output: false,
                        pricing: None,
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find(status_id.clone()).label(),
            Some("Session only · 1 model")
        );

        // A key that stayed in memory beside a working keychain says so too, and only
        // that key: OpenAI shares the store but not the label.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: false,
                    reason: None,
                },
                window,
                cx,
            );
            v.apply_core_event(session_only_event, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            window.find(status_id).label(),
            Some("Session only · 1 model")
        );
        assert_eq!(window.find(storage_id).label(), Some("Session only"));
        assert_eq!(
            window.find("provider-storage-OpenAI").label(),
            Some("Stored in OS Keychain")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sync_card_is_off_by_default_and_drives_the_sync_commands(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let open_chat = state.active_tree.as_ref().unwrap().conversation().id;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The card is the last one on the page.
        window.scroll(
            "settings-knowledge-card",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-2_000.))),
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("settings-sync-card").is_some());
        assert!(window.try_find("settings-sync-now-btn").is_none());

        // Nothing is sent without a folder and a passphrase.
        window.click("settings-sync-enable-btn", cx);
        assert!(commands.lock().unwrap().is_empty());

        let folder = view.read(cx).sync_folder_input().clone();
        folder.update(cx, |s, cx| s.set_value("/tmp/shared", window, cx));
        let passphrase = view.read(cx).sync_passphrase_input().clone();
        passphrase.update(cx, |s, cx| s.set_value("correct horse", window, cx));
        window.render_frame(cx);
        window.click("settings-sync-enable-btn", cx);
        assert!(passphrase.read(cx).value().is_empty());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SyncStatusChanged {
                    status: shale_core::SyncStatus {
                        folder_path: Some("/tmp/shared".into()),
                        problem: Some("the sync key is missing".into()),
                        ..Default::default()
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.scroll(
            "settings-sync-card",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-2_000.))),
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("settings-sync-problem").is_some());
        window.click("settings-sync-now-btn", cx);
        window.click("settings-sync-disable-btn", cx);

        // Only the chat on screen is loaded again after a merge.
        for ids in [vec![shale_core::ConversationId::new()], vec![open_chat]] {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationsSynced {
                        conversation_ids: ids,
                    },
                    window,
                    cx,
                );
            });
        }
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(matches!(
        cmds.as_slice(),
        [
            AppCommand::EnableSync { folder_path, passphrase },
            AppCommand::SyncNow,
            AppCommand::DisableSync,
            AppCommand::SelectConversation { conversation_id },
        ] if folder_path == "/tmp/shared"
            && passphrase.expose() == "correct horse"
            && *conversation_id == open_chat
    ));
}

#[gpui_kit::test]
fn settings_provider_and_empty_state_hints_reflect_secret_store_backend(cx: &mut TestAppContext) {
    let state = shale_ui::ShaleUiState::default();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Default OS-keychain-backed mode: empty chat, Providers, and Data all report OS keychain.
        assert_eq!(
            window.find("empty-state-description").label(),
            Some("Local-first. Any model. Your keys stay in the OS keychain.")
        );

        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-providers-subtitle").label(),
            Some(
                "API keys live exclusively in your OS keychain and are never stored in the database."
            )
        );
        assert_eq!(
            window.find("provider-storage-OpenAI").label(),
            Some("Stored in OS Keychain")
        );
        assert_eq!(
            window.find("provider-key-OpenAI").placeholder(),
            Some("Enter API key (stored in OS keychain)")
        );
        assert_eq!(
            window.find("provider-key-Anthropic").placeholder(),
            Some("Enter API key (stored in OS keychain)")
        );

        window.click("settings-nav-Data", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-external-config-desc").label(),
            Some(
                "Import MCP servers and provider definitions from existing AI tools. Extracted secrets are stored in the OS keychain."
            )
        );

        // 2. Switching to volatile session-only fallback updates every hint and placeholder live.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: true,
                    reason: Some("no default keychain in isolated home".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Data & Portability external config card warns about session-only storage.
        let volatile_ext_desc = window
            .find("settings-external-config-desc")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_ext_desc.contains("this session only"));
        assert!(volatile_ext_desc.contains("cleared on restart"));

        // Providers tab heading, per-card storage label, and existing API key input placeholders
        // all explain session-only storage BEFORE the user enters any key.
        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        let volatile_subtitle = window
            .find("settings-providers-subtitle")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_subtitle.contains("this session only"));
        assert!(volatile_subtitle.contains("cleared on restart"));
        assert_eq!(
            window.find("provider-storage-OpenAI").label(),
            Some("Session only")
        );
        assert_eq!(
            window.find("provider-key-OpenAI").placeholder(),
            Some("Enter API key (session only — cleared on restart)")
        );
        assert_eq!(
            window.find("provider-key-Anthropic").placeholder(),
            Some("Enter API key (session only — cleared on restart)")
        );

        // Installing a new provider preset while volatile also receives session-only placeholder & label.
        window.click("provider-preset-groq", cx);
        window.render_frame(cx);
        let groq_idx = view
            .read(cx)
            .state()
            .providers
            .iter()
            .position(|c| c.display_name == "Groq")
            .expect("Groq preset must be added");
        let groq_storage_id =
            gpui_kit::SharedString::from(format!("provider-storage-Groq-{groq_idx}"));
        let groq_key_id = gpui_kit::SharedString::from(format!("provider-key-Groq-{groq_idx}"));
        assert_eq!(
            window.find(groq_storage_id).label(),
            Some("Session only")
        );
        assert_eq!(
            window.find(groq_key_id).placeholder(),
            Some("Enter API key (session only — cleared on restart)")
        );

        // Saving a synthetic key in volatile mode shows the session-only badge. The engine, not the
        // form, reports the result.
        let openai_input = view
            .read(cx)
            .provider_key_input(ProviderKind::OpenAi)
            .expect("OpenAI input")
            .clone();
        openai_input.update(cx, |s, cx| {
            s.set_value("sk-synthetic-test-key", window, cx);
        });
        window.render_frame(cx);
        // Installing the preset above has already added its own notification.
        let notifications_before_save = view.read(cx).state().notifications.len();
        window.click("provider-save-OpenAI", cx);
        window.render_frame(cx);
        assert!(
            window
                .find("provider-status-OpenAI")
                .label()
                .unwrap()
                .starts_with("Session only · ")
        );
        assert_eq!(
            view.read(cx).state().notifications.len(),
            notifications_before_save
        );

        // Returning to empty chat state reflects session-only storage honestly.
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);
        let volatile_empty_desc = window
            .find("empty-state-description")
            .label()
            .unwrap()
            .to_owned();
        assert!(volatile_empty_desc.contains("this session only"));
        assert!(volatile_empty_desc.contains("cleared on restart"));

        // 3. Switching back to OS keychain restores persistent wording and placeholders everywhere.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SecretStoreStatusChanged {
                    volatile: false,
                    reason: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("empty-state-description").label(),
            Some("Local-first. Any model. Your keys stay in the OS keychain.")
        );

        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-providers-subtitle").label(),
            Some(
                "API keys live exclusively in your OS keychain and are never stored in the database."
            )
        );
        assert_eq!(
            window.find("provider-storage-OpenAI").label(),
            Some("Stored in OS Keychain")
        );
        assert_eq!(
            window.find("provider-key-OpenAI").placeholder(),
            Some("Enter API key (stored in OS keychain)")
        );
        assert_eq!(
            window
                .find(gpui_kit::SharedString::from(format!(
                    "provider-key-Groq-{groq_idx}"
                )))
                .placeholder(),
            Some("Enter API key (stored in OS keychain)")
        );
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SaveApiKey {
            provider: ProviderKind::OpenAi,
            ..
        }
    )));
}

#[gpui_kit::test]
fn settings_initial_volatile_secret_store_shows_session_only_hints_from_first_frame(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.secret_store_volatile = true;
    let (handle, _view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let empty_desc = window
            .find("empty-state-description")
            .label()
            .unwrap()
            .to_owned();
        assert!(empty_desc.contains("this session only"));
        assert!(empty_desc.contains("cleared on restart"));

        window.click("sidebar-settings", cx);
        window.render_frame(cx);
        let subtitle = window
            .find("settings-providers-subtitle")
            .label()
            .unwrap()
            .to_owned();
        assert!(subtitle.contains("this session only"));
        assert_eq!(
            window.find("provider-storage-Anthropic").label(),
            Some("Session only")
        );
        assert_eq!(
            window.find("provider-key-Anthropic").placeholder(),
            Some("Enter API key (session only — cleared on restart)")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn test_embeddings_button_sends_the_typed_endpoint_without_saving(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.knowledge_embeddings = shale_core::KnowledgeEmbeddingConfig {
        enabled: true,
        endpoint_url: " http://127.0.0.1:11434 ".into(),
        model: "nomic-embed-text".into(),
    };
    let (handle, _view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        window.click("settings-knowledge-embed-test-btn", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::TestKnowledgeEmbeddings { config }
            if config.endpoint_url == "http://127.0.0.1:11434"
                && config.model == "nomic-embed-text"
    )));
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, AppCommand::SavePreferences { .. }))
    );
}

#[gpui_kit::test]
fn issue_353_settings_presets_actions_stay_in_bounds_at_900x600(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));

    let check_presets_bounds = |window: &gpui_kit::Window,
                                presets: &[shale_core::AssistantPreset],
                                editing: bool,
                                ctx_label: &str| {
        let settings_view = window.find("shale-settings-view").bounds();
        let content_pane = window.find("settings-content-pane").bounds();
        let pane_left: f32 = content_pane.left().into();
        let pane_right: f32 = content_pane.right().into();
        let view_right: f32 = settings_view.right().into();
        assert!(
            pane_right <= view_right + 0.5,
            "{ctx_label}: content pane right ({pane_right:.1}) must stay within settings view ({view_right:.1})"
        );

        // Header actions ("New Preset", "Reset Built-ins")
        let new_btn = assert_in_horizontal_bounds(
            window,
            "settings-new-preset-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        let reset_btn = assert_in_horizontal_bounds(
            window,
            "settings-reset-builtin-presets-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        assert!(
            f32::from(new_btn.right()) <= f32::from(reset_btn.left()) + 0.5
                || f32::from(new_btn.bottom()) <= f32::from(reset_btn.top()) + 0.5,
            "{ctx_label}: New Preset and Reset Built-ins must not overlap"
        );

        // Editor header actions
        assert_in_horizontal_bounds(
            window,
            "settings-save-preset-btn",
            pane_left,
            pane_right,
            ctx_label,
        );
        if editing {
            assert_in_horizontal_bounds(
                window,
                "settings-preset-cancel-edit-btn",
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // Persistent field labels & inputs stay in bounds and retain usable widths
        for label_id in [
            "settings-preset-name-label",
            "settings-preset-desc-label",
            "settings-preset-icon-label",
            "settings-preset-model-label",
            "settings-preset-temp-label",
            "settings-preset-top-p-label",
            "settings-preset-max-tokens-label",
            "settings-preset-reasoning-hint",
            "settings-preset-prompt-label",
        ] {
            assert_in_horizontal_bounds(window, label_id, pane_left, pane_right, ctx_label);
        }
        let desc_bounds = assert_in_horizontal_bounds(
            window,
            "settings-preset-desc-input",
            pane_left,
            pane_right,
            ctx_label,
        );
        let model_bounds = assert_in_horizontal_bounds(
            window,
            "settings-preset-model-input",
            pane_left,
            pane_right,
            ctx_label,
        );
        assert!(
            f32::from(desc_bounds.size.width) >= 220.0,
            "{ctx_label}: preset description input must not be crushed to a fragment (got {:.1}px)",
            f32::from(desc_bounds.size.width)
        );
        assert!(
            f32::from(model_bounds.size.width) >= 220.0,
            "{ctx_label}: preset model input must not be crushed to a fragment (got {:.1}px)",
            f32::from(model_bounds.size.width)
        );
        for input_id in [
            "settings-preset-name-input",
            "settings-preset-icon-input",
            "settings-preset-temp-input",
            "settings-preset-top-p-input",
            "settings-preset-max-tokens-input",
        ] {
            let b = assert_in_horizontal_bounds(window, input_id, pane_left, pane_right, ctx_label);
            assert!(
                f32::from(b.size.width) >= 95.0,
                "{ctx_label}: input {input_id} must remain usable (got {:.1}px)",
                f32::from(b.size.width)
            );
        }

        // Hotkey, provider, and reasoning effort pills
        assert_in_horizontal_bounds(
            window,
            "settings-preset-slot-none",
            pane_left,
            pane_right,
            ctx_label,
        );
        for slot in 1u8..=9 {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-preset-slot-{slot}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
        assert_in_horizontal_bounds(
            window,
            "settings-preset-provider-auto",
            pane_left,
            pane_right,
            ctx_label,
        );
        for &prov in ProviderKind::ALL {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!(
                    "settings-preset-provider-{}",
                    prov.display_name()
                )),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
        for effort in ["Off", "Low", "Med", "High"] {
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-preset-effort-{effort}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }

        // Every preset card row action button
        for (idx, preset) in presets.iter().enumerate() {
            assert_in_horizontal_bounds(
                window,
                (
                    "settings-select-preset",
                    preset.id.as_uuid().as_u128() as usize,
                ),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-edit-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-duplicate-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
            assert_in_horizontal_bounds(
                window,
                gpui_kit::SharedString::from(format!("settings-delete-preset-{idx}")),
                pane_left,
                pane_right,
                ctx_label,
            );
        }
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let presets = view.read(cx).state().presets.clone();
        assert!(!presets.is_empty());

        // 1. 900x600 at 100% scale with sidebar open
        check_presets_bounds(window, &presets, false, "900x600 @ 100%");
        assert!(window.find("settings-new-preset-btn").visible());
        assert!(window.find("settings-reset-builtin-presets-btn").visible());

        // 2. 900x600 at 140% scale with sidebar open (default + editing states)
        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        check_presets_bounds(window, &presets, false, "900x600 @ 140%");
        assert!(window.find("settings-new-preset-btn").visible());
        assert!(window.find("settings-reset-builtin-presets-btn").visible());

        // Header actions remain clickable inside the 900x600 @ 140% viewport
        window.click("settings-new-preset-btn", cx);
        window.render_frame(cx);
        window.click("settings-reset-builtin-presets-btn", cx);
        window.render_frame(cx);

        // Scroll to the preset list and enter Edit mode to verify Edit header actions stay in bounds
        scroll_settings_until_visible(window, "settings-edit-preset-0", cx);
        window.click("settings-edit-preset-0", cx);
        window.render_frame(cx);
        check_presets_bounds(window, &presets, true, "900x600 @ 140% (editing)");
    })
    .unwrap();

    // 3. Wide viewport (1440x900 @ 100%) stays crisp on a single row for header actions and inputs
    cx.simulate_window_resize(handle.into(), size(px(1440.), px(900.)));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        let presets = view.read(cx).state().presets.clone();
        check_presets_bounds(window, &presets, false, "1440x900 @ 100%");

        let name_b = window.find("settings-preset-name-input").bounds();
        let desc_b = window.find("settings-preset-desc-input").bounds();
        let icon_b = window.find("settings-preset-icon-input").bounds();
        assert!(
            (f32::from(name_b.top()) - f32::from(desc_b.top())).abs() < 2.0
                && (f32::from(desc_b.top()) - f32::from(icon_b.top())).abs() < 2.0,
            "at 1440x900 preset identity fields should stay on one crisp horizontal row"
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::SavePreset { .. })),
        "clicking Reset Built-ins at 900x600 @ 140% must emit SavePreset commands"
    );
}

#[gpui_kit::test]
fn database_restore_asks_before_it_prepares_anything_305(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(2400.)));

    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    let choose = |cx: &mut TestAppContext| {
        click(cx, "database-restore-btn");
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| Some(vec!["/tmp/shale-backup.db".into()]));
        cx.run_until_parked();
    };
    let sent = || {
        let commands = commands.lock().unwrap();
        commands
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    AppCommand::BackupDatabase
                        | AppCommand::PrepareDatabaseRestore { .. }
                        | AppCommand::CancelDatabaseRestore
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };

    click(cx, "database-backup-btn");
    assert!(matches!(sent()[..], [AppCommand::BackupDatabase]));

    choose(cx);
    click(cx, "database-restore-dismiss-btn");
    assert_eq!(sent().len(), 1, "choosing a file must not start a restore");

    choose(cx);
    click(cx, "database-restore-confirm-btn");
    assert!(matches!(
        &sent()[1..],
        [AppCommand::PrepareDatabaseRestore { source_path }] if source_path == "/tmp/shale-backup.db"
    ));

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(window.try_find("database-restore-cancel-btn").is_none());
        view.update(cx, |view, cx| {
            let event = CoreEvent::DatabaseRestoreChanged { prepared: true };
            view.apply_core_event(event, window, cx);
        });
    })
    .unwrap();
    click(cx, "database-restore-cancel-btn");
    assert!(matches!(sent()[2..], [AppCommand::CancelDatabaseRestore]));
}

#[gpui_kit::test]
fn database_maintenance_card_drives_manual_compaction_cancel_and_attachment_gc_982(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    state.database_maintenance = shale_core::DatabaseMaintenanceStatus {
        database_bytes: 300 * 1024 * 1024,
        free_bytes: 16 * 1024 * 1024,
        legacy_compaction_needed: true,
        exceeds_auto_compaction_limit: true,
        required_db_volume_bytes: 856 * 1024 * 1024,
        required_temp_volume_bytes: 556 * 1024 * 1024,
        compaction_in_progress: false,
        attachment_gc_in_progress: false,
    };
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.), px(2800.)));

    let sent = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| {
                matches!(
                    cmd,
                    AppCommand::CompactDatabase
                        | AppCommand::CancelDatabaseCompaction
                        | AppCommand::RunAttachmentBlobGc
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let status_label = window
            .find("settings-database-maintenance-status")
            .label()
            .expect("legacy >256 MiB banner")
            .to_string();
        assert!(
            status_label.contains("256 MiB"),
            "expected >256 MiB warning banner, got {status_label:?}"
        );

        window.click("database-compact-btn", cx);
        window.render_frame(cx);
        assert!(matches!(sent()[..], [AppCommand::CompactDatabase]));

        // Simulate compaction starting -> Cancel button appears and emits CancelDatabaseCompaction.
        view.update(cx, |v, cx| {
            let mut running = v.state().database_maintenance.clone();
            running.compaction_in_progress = true;
            v.apply_core_event(
                CoreEvent::DatabaseMaintenanceStatusUpdated { status: running },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-database-compacting").is_some());
        window.click("database-compact-cancel-btn", cx);
        window.render_frame(cx);
        assert!(matches!(
            sent()[..],
            [
                AppCommand::CompactDatabase,
                AppCommand::CancelDatabaseCompaction
            ]
        ));

        // Simulate cancellation outcome -> result banner renders cleanly and buttons re-enable.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::DatabaseCompactionFinished {
                    result: shale_core::DatabaseCompactionResult::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("database-compact-cancel-btn").is_none());
        let cancel_msg = window
            .find("settings-database-compaction-result")
            .label()
            .expect("compaction result label")
            .to_string();
        assert!(cancel_msg.contains("cancelled"), "{cancel_msg:?}");

        // Trigger attachment blob GC and verify inline summary renders.
        window.click("database-gc-attachments-btn", cx);
        window.render_frame(cx);
        assert!(matches!(
            sent()[..],
            [
                AppCommand::CompactDatabase,
                AppCommand::CancelDatabaseCompaction,
                AppCommand::RunAttachmentBlobGc
            ]
        ));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::AttachmentBlobGcFinished {
                    summary: shale_core::AttachmentBlobMaintenanceSummary {
                        total_blobs: 5,
                        total_blob_bytes: 10240,
                        dangling_blob_refs: 1,
                        messages_with_dangling_refs: 1,
                        unreadable_messages: 0,
                        links_rebuilt: 2,
                        stale_links_removed: 1,
                        orphaned_blobs_deleted: 3,
                        reclaimed_bytes: 4096,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let gc_msg = window
            .find("settings-attachment-gc-result")
            .label()
            .expect("gc result label")
            .to_string();
        assert!(gc_msg.contains("3"), "{gc_msg:?}");
        assert!(gc_msg.contains("2"), "{gc_msg:?}");

        // Unreadable-only summary must explicitly report unreadable_messages count.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::AttachmentBlobGcFinished {
                    summary: shale_core::AttachmentBlobMaintenanceSummary {
                        total_blobs: 1,
                        total_blob_bytes: 1024,
                        dangling_blob_refs: 0,
                        messages_with_dangling_refs: 0,
                        unreadable_messages: 4,
                        links_rebuilt: 0,
                        stale_links_removed: 0,
                        orphaned_blobs_deleted: 0,
                        reclaimed_bytes: 0,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let unreadable_msg = window
            .find("settings-attachment-gc-result")
            .label()
            .expect("unreadable gc result label")
            .to_string();
        assert!(
            unreadable_msg.contains("4 unreadable message rows"),
            "{unreadable_msg:?}"
        );

        // Simulate GC starting then failing without any follow-up DatabaseMaintenanceStatusUpdated:
        // AttachmentBlobGcFailed alone must clear attachment_gc_in_progress and re-enable buttons.
        view.update(cx, |v, cx| {
            let mut running = v.state().database_maintenance.clone();
            running.attachment_gc_in_progress = true;
            v.apply_core_event(
                CoreEvent::DatabaseMaintenanceStatusUpdated { status: running },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().database_maintenance.attachment_gc_in_progress);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::AttachmentBlobGcFailed {
                    reason: "simulated disk I/O error".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().database_maintenance.attachment_gc_in_progress,
            "AttachmentBlobGcFailed must clear attachment_gc_in_progress without waiting for a status refresh"
        );
        window.click("database-gc-attachments-btn", cx);
        window.render_frame(cx);
        assert_eq!(sent().len(), 4);
    })
    .unwrap();
}

#[gpui_kit::test]
fn ollama_card_sets_context_size_and_residency_and_unloads(cx: &mut TestAppContext) {
    let state = shale_ui::ShaleUiState::default();
    let card = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::Ollama)
        .expect("ollama card")
        .id;
    let (handle, view, commands) = mount_window_with_size(
        cx,
        state,
        // Tall enough to show the Ollama card without scrolling.
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(2400.)),
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        window.click("provider-context-32k-Ollama", cx);
        window.click("provider-keep-unload-after-reply-Ollama", cx);
        let chosen = shale_core::OllamaSettings {
            context_tokens: Some(32_768),
            keep_loaded: shale_core::KeepLoaded::UnloadAfterReply,
        };
        assert!(
            matches!(
                commands.lock().unwrap().last(),
                Some(AppCommand::SavePreferences { preferences, .. })
                    if preferences.ollama.get(&card) == Some(&chosen)
            ),
            "both choices must be saved for this card"
        );

        window.click("provider-unload-Ollama", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::UnloadLocalModels {
                provider_id: Some(id),
                provider: ProviderKind::Ollama,
                model_id: None,
            }) if *id == card
        ));

        // The gauge shows the chosen size even for a model that no list contains.
        view.update(cx, |v, _| {
            let state = v.state_mut();
            state.active_provider = ProviderKind::Ollama;
            state.active_provider_id = Some(card);
            state.active_model_id = "typed-by-hand".into();
            assert_eq!(state.next_turn_context_budget("").limit_tokens, 32_768);

            // The shared list may describe a model of the same name on another server.
            let listed = |tokens| shale_core::ModelInfo {
                id: "typed-by-hand".into(),
                provider_kind: ProviderKind::Ollama,
                context_window: tokens,
                ..state.models[0].clone()
            };
            let (shared, own) = (listed(8_192), listed(16_384));
            state.models.push(shared);
            assert_eq!(state.active_context_window(), 32_768);
            // The card's own list knows the limit of its model.
            state.models_by_provider_id.insert(card, vec![own]);
            assert_eq!(state.active_context_window(), 16_384);
        });
    })
    .unwrap();
}

#[gpui_kit::test]
fn hosted_ollama_card_offers_no_memory_settings(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let card = state
        .providers
        .iter_mut()
        .find(|c| c.kind == ProviderKind::Ollama)
        .expect("ollama card");
    card.base_url = "https://ollama.com".into();
    let (handle, _view, _commands) = mount_window_with_size(
        cx,
        state,
        gpui_kit::size(gpui_kit::px(1440.), gpui_kit::px(2400.)),
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        assert!(window.try_find("provider-refresh-Ollama").is_some());
        assert!(window.try_find("provider-unload-Ollama").is_none());
        assert!(window.try_find("provider-context-32k-Ollama").is_none());
    })
    .unwrap();
}

/// The keychain can refuse the removal, so the card shows the key until the engine
/// reports that it is gone.
#[gpui_kit::test]
fn clearing_a_key_shows_it_until_the_engine_confirms_the_removal(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Providers;
    let openai = state
        .providers
        .iter()
        .find(|c| c.kind == ProviderKind::OpenAi)
        .unwrap()
        .id;
    state.configured_keys = vec![ProviderKind::OpenAi];
    state.configured_provider_ids = vec![openai];
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let before = window
            .find("provider-status-OpenAI")
            .label()
            .unwrap()
            .to_owned();
        assert_ne!(before, "Not configured");

        window.click("provider-delete-key-OpenAI", cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::DeleteApiKey { .. }))
        );
        assert_eq!(
            window.find("provider-status-OpenAI").label(),
            Some(before.as_str())
        );
        assert!(window.try_find("provider-delete-key-OpenAI").is_some());

        let providers = view.read(cx).state().providers.clone();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys: Vec::new(),
                    configured_provider_ids: Vec::new(),
                    session_only_provider_ids: Vec::new(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("provider-status-OpenAI").label(),
            Some("Not configured")
        );
        assert!(window.try_find("provider-delete-key-OpenAI").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn knowledge_folder_row_shows_limit_and_opens_skipped_files(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-knowledge-skipped-0").is_none());
        assert!(window.try_find("settings-knowledge-limit-0").is_none());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeFoldersUpdated {
                    folders: vec![shale_core::KnowledgeFolderSummary {
                        id: "docs".into(),
                        name: "docs".into(),
                        root_path: "/tmp/docs".into(),
                        enabled: true,
                        doc_count: 10_000,
                        chunk_count: 20_000,
                        semantic_chunk_count: None,
                        last_indexed_at: None,
                        index_report: Some(shale_core::KnowledgeIndexReport {
                            skipped_files: vec![shale_core::KnowledgeSkippedFile {
                                relative_path: "big.md".into(),
                                reason: shale_core::KnowledgeSkipReason::TooLarge,
                                earlier_passages_kept: false,
                            }],
                            failed_count: 1,
                            online_only_count: 2,
                            truncated: true,
                            eligible_files: 12_000,
                            ..Default::default()
                        }),
                        index_state: shale_core::KnowledgeIndexState::Ready,
                        storage_bytes: None,
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let folder = &view.read(cx).state().knowledge_folders[0];
        assert_eq!(
            folder.skipped_files_summary().as_deref(),
            Some("1 file could not be indexed · 2 online-only files skipped")
        );
        assert!(
            folder
                .index_limit_notice()
                .unwrap()
                .starts_with("Indexed 10,000 of 12,000 files (limit reached).")
        );
        assert!(window.try_find("settings-knowledge-limit-0").is_some());

        let list = "settings-knowledge-skipped-list-0";
        assert!(window.try_find(list).is_none());
        window.click("settings-knowledge-skipped-0", cx);
        window.render_frame(cx);
        assert!(window.try_find(list).is_some());
        window.click("settings-knowledge-skipped-0", cx);
        window.render_frame(cx);
        assert!(window.try_find(list).is_none());
    })
    .unwrap();
}

fn knowledge_folder_summary(
    index_state: shale_core::KnowledgeIndexState,
) -> shale_core::KnowledgeFolderSummary {
    shale_core::KnowledgeFolderSummary {
        id: "docs".into(),
        name: "docs".into(),
        root_path: "/tmp/docs".into(),
        enabled: true,
        doc_count: 3_000,
        chunk_count: 9_000,
        semantic_chunk_count: None,
        last_indexed_at: Some(chrono::Utc::now() - chrono::Duration::hours(3)),
        index_report: None,
        index_state,
        storage_bytes: Some(41 * 1024 * 1024),
    }
}

fn data_settings_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    state
}

#[gpui_kit::test]
fn knowledge_folder_row_shows_the_state_of_its_index(cx: &mut TestAppContext) {
    use shale_core::KnowledgeIndexState as State;

    let (handle, view, commands) = mount_window(cx, data_settings_state());
    cx.update_window(handle.into(), |_, window, cx| {
        for (index_state, badge) in [
            (State::Never, Some("Needs indexing")),
            (State::Stopped, Some("Indexing stopped")),
            (State::Queued, Some("Waiting to index…")),
            (State::Indexing, Some("Indexing…")),
            (State::Unreachable, Some("Not reachable")),
            (State::Failed("disk error".into()), Some("Indexing failed")),
            (State::Ready, None),
        ] {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::KnowledgeFoldersUpdated {
                        folders: vec![knowledge_folder_summary(index_state)],
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(
                window.try_find("settings-knowledge-state-0").is_some(),
                badge.is_some()
            );
            let folder = &view.read(cx).state().knowledge_folders[0];
            assert_eq!(folder.index_badge(), badge);
            let reindexes = || {
                let sent = commands.lock().unwrap();
                sent.iter()
                    .filter(|c| matches!(c, AppCommand::ReindexKnowledgeFolder { .. }))
                    .count()
            };
            let can_start = !matches!(folder.index_state, State::Queued | State::Indexing);
            let before = reindexes();
            window.click("settings-knowledge-reindex-0", cx);
            assert_eq!(reindexes() - before, usize::from(can_start), "{badge:?}");
            let folder = &view.read(cx).state().knowledge_folders[0];
            assert_eq!(
                folder.index_summary().as_deref(),
                Some("Indexed 3h ago · 41.0 MB")
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn unreachable_folder_says_that_it_can_be_quoted_and_offers_to_confirm(cx: &mut TestAppContext) {
    use shale_core::KnowledgeIndexState as State;

    let (handle, view, commands) = mount_window(cx, data_settings_state());
    cx.update_window(handle.into(), |_, window, cx| {
        let button = "settings-knowledge-as-is-0";
        for (index_state, doc_count, offered) in [
            (State::Ready, 3_000, false),
            // Never indexed: there is nothing to lose or to confirm.
            (State::Unreachable, 0, false),
            (State::Unreachable, 3_000, true),
        ] {
            let mut folder = knowledge_folder_summary(index_state);
            folder.doc_count = doc_count;
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::KnowledgeFoldersUpdated {
                        folders: vec![folder],
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(window.try_find(button).is_some(), offered);
        }
        let problem = view.read(cx).state().knowledge_folders[0]
            .index_problem()
            .unwrap();
        assert!(
            problem.contains("chats can still quote it")
                && problem.contains("“Index as it is now” or remove it")
        );
        window.click(button, cx);
        assert!(commands.lock().unwrap().iter().any(
            |c| matches!(c, AppCommand::IndexKnowledgeFolderAsIs { folder_id } if folder_id == "docs")
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn removing_a_knowledge_folder_asks_first(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, data_settings_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let is_remove = |c: &AppCommand| matches!(c, AppCommand::RemoveKnowledgeFolder { .. });
        for dismiss in ["button", "escape"] {
            window.click("settings-knowledge-remove-0", cx);
            window.render_frame(cx);
            assert!(window.try_find("delete-confirm-accept").is_some());
            let question = view.read(cx).state().knowledge_folders[0].remove_question();
            assert!(question.contains("Your own files stay where they are"));
            if dismiss == "button" {
                window.click("delete-confirm-cancel", cx);
            } else {
                window.press("escape", cx);
            }
            window.render_frame(cx);
            assert!(
                window.try_find("delete-confirm-accept").is_none(),
                "{dismiss}"
            );
            assert!(!commands.lock().unwrap().iter().any(is_remove));
        }

        window.click("settings-knowledge-remove-0", cx);
        window.render_frame(cx);
        window.click("delete-confirm-accept", cx);
        assert!(view.read(cx).state().knowledge_folders.is_empty());
        assert!(commands.lock().unwrap().iter().any(is_remove));
    })
    .unwrap();
}

#[gpui_kit::test]
fn paths_of_skipped_files_stay_visible_in_a_narrow_window(cx: &mut TestAppContext) {
    let mut folder = knowledge_folder_summary(shale_core::KnowledgeIndexState::Ready);
    folder.index_report = Some(shale_core::KnowledgeIndexReport {
        skipped_files: vec![shale_core::KnowledgeSkippedFile {
            relative_path: "projects/notes/.gitignore".into(),
            // The longest status text there is.
            reason: shale_core::KnowledgeSkipReason::IgnoreFileUnavailable,
            earlier_passages_kept: true,
        }],
        failed_count: 1,
        ..Default::default()
    });
    let (handle, view, _commands) =
        mount_window_with_size(cx, data_settings_state(), size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeFoldersUpdated {
                    folders: vec![folder],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("settings-knowledge-skipped-0", cx);
        window.render_frame(cx);
        let path = window.find("knowledge-skipped-path-0-0").bounds();
        assert!(path.size.width > px(200.), "{:?}", path.size.width);
    })
    .unwrap();
}

#[gpui_kit::test]
fn knowledge_index_progress_offers_cancel_until_the_index_ends(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.inspector_collapsed = false;
    let folder_id = state.knowledge_folders[0].id.clone();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("inspector-knowledge-cancel-0").is_none());
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeIndexProgress {
                    folder_id: folder_id.clone(),
                    done: 12,
                    total: 300,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().knowledge_index_progress[&folder_id].label(),
            "Indexing 12/300"
        );
        assert!(window.try_find("inspector-knowledge-reindex-0").is_none());
        window.click("inspector-knowledge-cancel-0", cx);

        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        assert!(window.try_find("settings-knowledge-reindex-0").is_none());
        window.click("settings-knowledge-cancel-0", cx);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeIndexEnded {
                    folder_id: folder_id.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-knowledge-cancel-0").is_none());
        assert!(window.try_find("settings-knowledge-reindex-0").is_some());

        // A resync shows the runs this window missed and clears those that ended.
        for (indexes, is_running) in [
            (
                vec![shale_core::KnowledgeIndexRun {
                    folder_id: folder_id.clone(),
                    done: 3,
                    total: 9,
                }],
                true,
            ),
            (Vec::new(), false),
        ] {
            view.update(cx, |v, cx| {
                v.apply_core_event(CoreEvent::KnowledgeIndexesRunning { indexes }, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window.try_find("settings-knowledge-cancel-0").is_some(),
                is_running
            );
            assert_eq!(
                window.try_find("settings-knowledge-reindex-0").is_some(),
                !is_running
            );
        }
    })
    .unwrap();

    let cancels = commands
        .lock()
        .unwrap()
        .iter()
        .filter(
            |c| matches!(c, AppCommand::CancelKnowledgeIndex { folder_id: id } if *id == folder_id),
        )
        .count();
    assert_eq!(cancels, 2);
}

#[gpui_kit::test]
fn plain_language_copy_toasts_and_compact_zoom_bounds(cx: &mut TestAppContext) {
    use shale_ui::i18n::Translate as _;

    let mut state = demo_showcase_state();
    state.ui_font_scale = 1.40;
    state.knowledge_embeddings = shale_core::KnowledgeEmbeddingConfig::default();
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(1024.), px(700.)));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Settings > Data: plain-language knowledge labels, toasts, and compact 1024x700 @ 140% bounds.
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Data", cx);
        window.render_frame(cx);

        let data_card = window.find("settings-knowledge-card");
        assert_eq!(data_card.label(), Some("Local knowledge"));
        assert_eq!(
            window.find("settings-rag-global-toggle").label(),
            Some("Local knowledge")
        );
        let data_b = data_card.bounds();
        assert!(
            f32::from(data_b.right()) <= 1024.0 + 0.5,
            "settings-knowledge-card overflows 1024px at 140% scale: {data_b:?}"
        );

        window.click("settings-knowledge-semantic-toggle", cx);
        window.render_frame(cx);
        window.click("settings-knowledge-embed-save-btn", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.message == "Using built-in keyword search.")
        );

        let mut prefs = view.read(cx).state().to_preferences();
        prefs.knowledge_embeddings = shale_core::KnowledgeEmbeddingConfig {
            enabled: true,
            endpoint_url: "http://127.0.0.1:11434/v1".into(),
            model: "nomic-embed-text".into(),
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("settings-knowledge-embed-save-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.iter().any(|n| {
            n.message == "Embedding model set to nomic-embed-text. Reindex your folders to use it."
        }));

        // Settings > Keybindings: no portal wording on card aria label; check-again button fits.
        window.click("settings-nav-Keybindings", cx);
        window.render_frame(cx);
        let hotkey_card = window.find("global-hotkey-settings-card");
        assert_eq!(
            hotkey_card.label(),
            Some("Global Quick Ask shortcut and status")
        );
        let refresh_b = window.find("global-hotkey-refresh-btn").bounds();
        assert!(
            f32::from(refresh_b.right()) <= 1024.0 + 0.5,
            "global-hotkey-refresh-btn overflows 1024px at 140% scale: {refresh_b:?}"
        );

        // Settings > Prompts: placeholder & empty import toast avoid Rust type name.
        window.click("settings-nav-Prompts", cx);
        window.render_frame(cx);
        let json_io = view.read(cx).prompt_json_io_input().clone();
        assert_eq!(
            json_io.read(cx).presentation().placeholder().as_ref(),
            "Paste exported prompts (JSON)…"
        );
        window.click("settings-prompt-import-merge-btn", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| { n.message == "Paste exported prompts (JSON) before importing." })
        );

        // Settings > MCP Servers: Local command / Remote URL labels, aria labels, and validation toasts.
        window.click("settings-nav-MCP Servers", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-mcp-cmd-input").label(),
            Some("MCP local command")
        );
        assert_eq!(
            window.find("settings-mcp-args-input").label(),
            Some("MCP command arguments")
        );
        for id in [
            "settings-mcp-transport-stdio",
            "settings-mcp-transport-http",
        ] {
            let b = window.find(id).bounds();
            assert!(
                f32::from(b.right()) <= 1024.0 + 0.5,
                "{id} overflows 1024px at 140% scale: {b:?}"
            );
        }
        // Scroll the MCP form button into view at 1024x700 @ 140% scale.
        for _ in 0..10 {
            let visible = window
                .try_find("settings-add-mcp-btn")
                .is_some_and(|el| f32::from(el.bounds().bottom()) <= 700.0 - 4.0);
            if visible {
                break;
            }
            window.scroll(
                "settings-content-pane",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-150.))),
                cx,
            );
            window.render_frame(cx);
        }
        window.click("settings-add-mcp-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.iter().any(|n| {
            n.message == "Enter both a server name and a local command or remote URL."
        }));

        // Settings > Providers: discovered runtime button says Add and fits at 1024px @ 140%.
        window.click("settings-nav-Providers", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![shale_core::DiscoveredRuntimeSummary {
                        preset_id: "lm-studio".into(),
                        display_name: "LM Studio".into(),
                        kind: ProviderKind::LmStudio,
                        base_url: "http://127.0.0.1:1234/v1".into(),
                        online: true,
                        models: vec![],
                        detected_server: Some("LM Studio".into()),
                    }],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let add_btn = window.find("discovered-runtime-install-0");
        assert!(
            f32::from(add_btn.bounds().right()) <= 1024.0 + 0.5,
            "discovered-runtime-install-0 overflows 1024px at 140% scale: {:?}",
            add_btn.bounds()
        );

        // Settings > Appearance: plain-language subtitle in every locale without WCAG/Zed jargon.
        window.click("settings-nav-Appearance", cx);
        window.render_frame(cx);
        assert_eq!(
            shale_core::UiLocale::En.t("appearance-subtitle"),
            "Themes, text size, and contrast."
        );
        for &locale in shale_core::UiLocale::ALL {
            let subtitle = locale.t("appearance-subtitle");
            assert!(
                !subtitle.contains("WCAG") && !subtitle.contains("Zed"),
                "locale {locale:?} appearance-subtitle contains jargon: {subtitle}"
            );
        }
    })
    .unwrap();
}
