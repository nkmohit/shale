use super::helpers::*;
use super::*;
use shale_ui::{
    apply_shale_dark, builtin_all_themes, builtin_theme_by_name, is_shale_theme_applied,
};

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
        // 4 MCP editor inputs + 2 initial secret row inputs + 1 external config path input = 7
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_mcp + 7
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
        // 5 new Data inputs (external_config_path_input was already initialized on MCP tab)
        assert_eq!(
            view.read(cx).initialized_deferred_input_count(),
            before_data + 5
        );
        let _ = view.read(cx).knowledge_folder_input().read(cx).value();
        let _ = view.read(cx).import_path_input().read(cx).value();
        let _ = view.read(cx).export_path_input().read(cx).value();

        let before_providers = view.read(cx).initialized_deferred_input_count();
        window.click("settings-nav-Providers", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).initialized_deferred_input_count() > before_providers,
            "opening Providers tab should lazily materialize provider inputs"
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
