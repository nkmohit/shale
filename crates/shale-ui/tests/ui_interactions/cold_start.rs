use super::helpers::*;
use super::*;
use gpui_kit::{App, Window};
use shale_ui::{
    apply_shale_dark, builtin_all_themes, builtin_theme_by_name, is_shale_theme_applied,
};

/// Delivers the provider list as the engine does during bootstrap, with this Ollama base URL.
fn send_providers_updated(
    view: &Entity<ShaleRootView>,
    ollama_url: &str,
    window: &mut Window,
    cx: &mut App,
) {
    let mut providers = shale_core::ProviderConfig::default_configs();
    providers
        .iter_mut()
        .find(|p| p.kind == ProviderKind::Ollama)
        .expect("default Ollama provider")
        .base_url = ollama_url.into();
    view.update(cx, |v, cx| {
        v.apply_core_event(
            CoreEvent::ProvidersUpdated {
                providers,
                configured_keys: vec![],
                configured_provider_ids: vec![],
                session_only_provider_ids: vec![],
            },
            window,
            cx,
        );
    });
    window.render_frame(cx);
}

#[gpui_kit::test]
fn startup_events_create_no_inputs_and_first_open_shows_newest_values(cx: &mut TestAppContext) {
    // Tall enough to show the whole Data tab without scrolling.
    let (handle, view, commands) = mount_window_with_size(
        cx,
        shale_ui::ShaleUiState::default(),
        size(px(1440.), px(3200.)),
    );

    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 0);
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 0);

        send_providers_updated(&view, "http://127.0.0.1:11111", window, cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 0);

        let mut preferences = shale_core::AppPreferences {
            inspector_collapsed: true,
            monthly_budget_usd: 42.5,
            ..Default::default()
        };
        // The embedding fields are only shown while semantic search is on.
        preferences.knowledge_embeddings.enabled = true;
        preferences.knowledge_embeddings.endpoint_url = "http://127.0.0.1:33333/v1".into();
        preferences.knowledge_embeddings.model = "saved-embed-model".into();
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 0);

        // A later update, still before Settings is opened, must win over the first one.
        send_providers_updated(&view, "http://127.0.0.1:22222", window, cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 0);

        window.click("sidebar-settings", cx);
        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        for config in view.read(cx).state().providers.clone() {
            assert_eq!(
                view.read(cx)
                    .provider_url_input_by_id(config.id)
                    .expect("base URL input")
                    .read(cx)
                    .value(),
                config.base_url
            );
        }
        assert_eq!(
            view.read(cx)
                .provider_url_input(ProviderKind::Ollama)
                .expect("Ollama URL input")
                .read(cx)
                .value(),
            "http://127.0.0.1:22222"
        );

        window.click("settings-nav-Usage & Cost", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).monthly_budget_input().read(cx).value(),
            "42.50"
        );

        window.click("settings-nav-Data", cx);
        window.render_frame(cx);
        // Saving unchanged fields sends what they show.
        window.click("settings-knowledge-embed-save-btn", cx);
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::SavePreferences { preferences, .. }
            if preferences.knowledge_embeddings.endpoint_url == "http://127.0.0.1:33333/v1"
                && preferences.knowledge_embeddings.model == "saved-embed-model"
    )));
}

#[gpui_kit::test]
fn standalone_quick_ask_window_never_creates_provider_inputs(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.standalone_quick_ask = true;
    state.quick_ask_open = true;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        send_providers_updated(&view, "http://127.0.0.1:22222", window, cx);
        // Only the Quick Ask prompt itself.
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn cold_start_defers_secondary_inputs_until_each_surface_opens(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Cold-start Chat frame must not allocate any of the 49 deferred
        // secondary inputs (Settings forms, Inspector, Arena, Quick Ask,
        // Global Search, In-Chat Find, Sidebar inline editors).
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            0,
            "default cold-start Chat frame should allocate zero deferred secondary inputs"
        );

        // The engine sends the provider list during every bootstrap.
        send_providers_updated(&view, "http://127.0.0.1:22434", window, cx);
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            0,
            "a startup ProvidersUpdated event should not create provider inputs"
        );

        // Pre-warmed global popover accessors remain immediately usable.
        let _ = view.read(cx).palette_input().read(cx).value();
        let _ = view.read(cx).model_picker_input().read(cx).value();

        // Global Search lazily allocates its input on open.
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 1);
        assert_eq!(view.read(cx).global_search_input().read(cx).value(), "");

        // In-Chat Find lazily allocates its input on open.
        view.update(cx, |v, cx| v.open_in_chat_find(window, cx));
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 2);
        assert_eq!(view.read(cx).in_chat_find_input().read(cx).value(), "");

        // Quick Ask lazily allocates its input on open.
        view.update(cx, |v, cx| v.open_quick_ask(window, cx));
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 3);
        assert_eq!(view.read(cx).quick_ask_input().read(cx).value(), "");

        // Arena lazily allocates its composer on mode switch.
        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 4);
        assert_eq!(view.read(cx).arena_composer_input().read(cx).value(), "");

        // Inspector lazily allocates max_tokens on expand, and keeps the inline
        // system prompt textarea deferred until opened.
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
            v.toggle_inspector(window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 5);
        let _ = view.read(cx).max_tokens_input().read(cx).value();

        // Visiting Settings tabs lazily allocates only the active tab's inputs.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::General;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        // General tab owns zero text inputs.
        assert_eq!(view.read(cx).initialized_deferred_input_count(), 5);

        let before_appearance = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Appearance", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_appearance + 1
        );
        let _ = view.read(cx).zed_theme_input().read(cx).value();

        let before_cost = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Usage & Cost", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_cost + 1
        );
        let _ = view.read(cx).monthly_budget_input().read(cx).value();

        let before_mcp = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-MCP Servers", cx);
        window.render_frame(cx);
        // 4 MCP editor inputs + 2 initial secret row inputs + 1 external config path input
        // + 2 web search inputs = 9
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_mcp + 9
        );
        let _ = view.read(cx).new_mcp_name_input().read(cx).value();
        let _ = view.read(cx).external_config_path_input().read(cx).value();

        let before_presets = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Presets", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_presets + 8
        );
        let _ = view.read(cx).new_preset_name_input().read(cx).value();
        let _ = view.read(cx).new_preset_prompt_input().read(cx).value();

        let before_prompts = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Prompts", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_prompts + 5
        );
        let _ = view.read(cx).prompt_cmd_input().read(cx).value();
        let _ = view.read(cx).prompt_json_io_input().read(cx).value();

        let before_data = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Data", cx);
        window.render_frame(cx);
        // 7 new Data inputs, two of them for sync (external_config_path_input was already initialized on MCP tab)
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_data + 7
        );
        let _ = view.read(cx).knowledge_folder_input().read(cx).value();
        let _ = view.read(cx).import_path_input().read(cx).value();
        let _ = view.read(cx).export_path_input().read(cx).value();

        let before_providers = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        // One API key input, one base URL input and two price inputs for each provider.
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_providers + 4 * view.read(cx).state().providers.len()
        );
        assert!(
            view.read(cx)
                .provider_key_input(ProviderKind::Anthropic)
                .is_some()
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn cold_start_theme_fast_path_and_deduplication_track_applied_state(cx: &mut TestAppContext) {
    // Fast-path theme lookup must cover every built-in theme identically.
    for theme in builtin_all_themes() {
        let resolved = builtin_theme_by_name(&theme.name)
            .unwrap_or_else(|| panic!("missing builtin_theme_by_name entry for {}", theme.name));
        assert_eq!(resolved.name, theme.name);
        assert_eq!(resolved.appearance, theme.appearance);
    }
    assert!(builtin_theme_by_name("Nonexistent Theme").is_none());

    // Pre-apply Shale Dark just like `main.rs`, then mount a default ShaleRootView
    // and deliver matching PreferencesLoaded; theme state must stay synchronized.
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
        apply_shale_dark(cx);
        assert!(is_shale_theme_applied(
            "Shale Dark",
            true,
            1.0,
            14.0,
            13.0,
            cx
        ));
        assert!(!is_shale_theme_applied(
            "Shale Light",
            false,
            1.0,
            14.0,
            13.0,
            cx
        ));
        assert!(!is_shale_theme_applied(
            "Shale Dark",
            true,
            1.1,
            14.0,
            13.0,
            cx
        ));
    });

    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: shale_core::AppPreferences::default(),
                },
                window,
                cx,
            );
        });
        assert!(is_shale_theme_applied(
            "Shale Dark",
            true,
            1.0,
            14.0,
            13.0,
            cx
        ));
    })
    .unwrap();
}
