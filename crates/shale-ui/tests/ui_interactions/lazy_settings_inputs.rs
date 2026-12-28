//! Settings inputs are created on first use, from a path that also runs on every render.
//! These tests fill each of them, render again, save, and check what is emitted, so a render that
//! writes the saved value back over unsaved text fails here. Text is typed with real key events,
//! except in the two JSON fields (prompt library and Zed theme), which are filled with `set_value`.

use super::helpers::*;
use super::*;
use gpui_kit::{App, SharedString, Window};

/// Tall enough to show every Settings tab without scrolling.
const WINDOW_HEIGHT: f32 = 3200.;

fn mount_settings(
    cx: &mut TestAppContext,
    mut state: shale_ui::ShaleUiState,
    tab: SettingsTab,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    state.mode = AppMode::Settings;
    state.settings_tab = tab;
    let mounted = mount_window_with_size(cx, state, size(px(1440.), px(WINDOW_HEIGHT)));
    cx.update_window(mounted.0.into(), |_, window, cx| window.render_frame(cx))
        .unwrap();
    mounted
}

/// Replaces the text of the input `id` through real focus and key events.
fn type_into(window: &mut Window, id: &str, text: &str, cx: &mut App) {
    window.click(SharedString::from(id.to_owned()), cx);
    window.render_frame(cx);
    window.press(&mod_shortcut("a"), cx);
    window.input(text, cx);
}

fn render_again(window: &mut Window, cx: &mut App) {
    window.render_frame(cx);
    window.render_frame(cx);
}

#[gpui_kit::test]
fn typed_provider_url_and_key_survive_render_and_are_saved(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_settings(
        cx,
        shale_ui::ShaleUiState::default(),
        SettingsTab::Providers,
    );
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "provider-url-Ollama", "http://10.0.0.5:11434", cx);
        type_into(window, "provider-key-Anthropic", "test-key-395", cx);
        render_again(window, cx);

        // Leaving the tab and coming back runs the tab-open path as well.
        window.click("settings-nav-General", cx);
        window.render_frame(cx);
        window.click("settings-nav-Providers", cx);
        render_again(window, cx);
        assert_eq!(
            view.read(cx)
                .provider_url_input(ProviderKind::Ollama)
                .expect("Ollama URL input")
                .read(cx)
                .value(),
            "http://10.0.0.5:11434"
        );

        window.click("provider-save-Ollama", cx);
        window.click("provider-save-Anthropic", cx);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SaveProviderConfig { config }
            if config.kind == ProviderKind::Ollama && config.base_url == "http://10.0.0.5:11434"
    )));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SaveApiKey { provider: ProviderKind::Anthropic, api_key, .. }
            if api_key.expose() == "test-key-395"
    )));
}

#[gpui_kit::test]
fn typed_mcp_server_survives_render_and_is_saved(cx: &mut TestAppContext) {
    let (handle, _, commands) =
        mount_settings(cx, shale_ui::ShaleUiState::default(), SettingsTab::Mcp);
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "settings-mcp-name-input", "Memory", cx);
        type_into(window, "settings-mcp-cmd-input", "npx", cx);
        type_into(window, "settings-mcp-args-input", "-y memory-server", cx);
        type_into(window, "settings-mcp-timeout-input", "45", cx);
        type_into(window, "settings-mcp-secret-key-0", "TOKEN", cx);
        type_into(window, "settings-mcp-secret-val-0", "secret-value", cx);
        type_into(
            window,
            "settings-mcp-import-path-input",
            "/tmp/mcp.json",
            cx,
        );
        render_again(window, cx);
        window.click("settings-add-mcp-btn", cx);
        window.click("settings-mcp-import-custom-btn", cx);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    let config = commands
        .iter()
        .find_map(|c| match c {
            AppCommand::SaveMcpServer { config } => Some(config),
            _ => None,
        })
        .expect("SaveMcpServer emitted");
    assert_eq!(config.name, "Memory");
    assert_eq!(config.tool_timeout_secs, Some(45));
    let shale_core::McpTransport::Stdio { command, args, env } = &config.transport else {
        panic!("expected a stdio server");
    };
    assert_eq!(command, "npx");
    assert_eq!(args, &["-y", "memory-server"]);
    assert_eq!(env.get("TOKEN").map(String::as_str), Some("secret-value"));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::ImportExternalConfig { source_path, .. } if source_path == "/tmp/mcp.json"
    )));
}

#[gpui_kit::test]
fn typed_preset_survives_render_and_is_saved(cx: &mut TestAppContext) {
    let (handle, view, commands) =
        mount_settings(cx, shale_ui::ShaleUiState::default(), SettingsTab::Presets);
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "settings-preset-name-input", "Reviewer", cx);
        type_into(window, "settings-preset-desc-input", "Reads diffs", cx);
        type_into(window, "settings-preset-icon-input", "terminal", cx);
        type_into(window, "settings-preset-model-input", "model-x", cx);
        type_into(window, "settings-preset-temp-input", "0.5", cx);
        type_into(window, "settings-preset-top-p-input", "0.25", cx);
        type_into(window, "settings-preset-max-tokens-input", "1234", cx);
        let prompt = view.read(cx).new_preset_prompt_input().clone();
        prompt.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        window.input("Be strict.", cx);
        render_again(window, cx);
        window.click("settings-save-preset-btn", cx);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    let preset = commands
        .iter()
        .find_map(|c| match c {
            AppCommand::SavePreset { preset } => Some(preset),
            _ => None,
        })
        .expect("SavePreset emitted");
    assert_eq!(preset.name, "Reviewer");
    assert_eq!(preset.description, "Reads diffs");
    assert_eq!(preset.icon, "terminal");
    assert_eq!(preset.default_model.as_deref(), Some("model-x"));
    assert_eq!(preset.default_params.temperature, Some(0.5));
    assert_eq!(preset.default_params.top_p, Some(0.25));
    assert_eq!(preset.default_params.max_tokens, Some(1234));
    assert_eq!(preset.system_prompt, "Be strict.");
}

#[gpui_kit::test]
fn typed_prompt_and_import_json_survive_render_and_are_saved(cx: &mut TestAppContext) {
    let state = shale_ui::ShaleUiState::default();
    let library_json = state.prompt_library.export_json().expect("export library");
    let (handle, view, commands) = mount_settings(cx, state, SettingsTab::Prompts);
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "settings-prompt-cmd-input", "/lazy-check", cx);
        type_into(window, "settings-prompt-title-input", "Lazy check", cx);
        type_into(window, "settings-prompt-desc-input", "Checks inputs", cx);
        let body = view.read(cx).prompt_body_input().clone();
        body.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        window.input("Check the inputs.", cx);
        let json_io = view.read(cx).prompt_json_io_input().clone();
        json_io.update(cx, |input, cx| {
            input.set_value(library_json.clone(), window, cx)
        });
        render_again(window, cx);
        window.click("settings-save-prompt-btn", cx);
        window.click("settings-prompt-import-merge-btn", cx);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SavePromptTemplate { template }
            if template.command == "/lazy-check"
                && template.title == "Lazy check"
                && template.description == "Checks inputs"
                && template.body == "Check the inputs."
    )));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::ImportPromptTemplates { json, .. } if json == library_json.trim()
    )));
}

#[gpui_kit::test]
fn typed_budget_and_theme_survive_render_and_are_saved(cx: &mut TestAppContext) {
    let theme_json = r##"{"name":"One","themes":[{"name":"One Dark","appearance":"dark","style":{"background":"#282c33"}}]}"##;
    let (handle, view, commands) = mount_settings(
        cx,
        shale_ui::ShaleUiState::default(),
        SettingsTab::UsageCost,
    );
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "cost-monthly-budget-input", "73.50", cx);
        render_again(window, cx);
        window.click("cost-monthly-budget-save", cx);

        window.click("settings-nav-Appearance", cx);
        window.render_frame(cx);
        let theme = view.read(cx).zed_theme_input().clone();
        theme.update(cx, |input, cx| input.set_value(theme_json, window, cx));
        render_again(window, cx);
        window.click("apply-zed-theme-btn", cx);
    })
    .unwrap();
    // The pasted theme is parsed in the background.
    cx.run_until_parked();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::UpdateMonthlyBudget { monthly_budget_usd, .. }
            if (monthly_budget_usd - 73.5).abs() < 1e-9
    )));
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, AppCommand::ImportZedTheme { json } if json == theme_json))
    );
}

#[gpui_kit::test]
fn typed_data_paths_and_embedding_settings_survive_render_and_are_saved(cx: &mut TestAppContext) {
    // Export needs an active conversation.
    let (handle, _, commands) =
        mount_settings(cx, pending_approval_state(json!({})), SettingsTab::Data);
    cx.update_window(handle.into(), |_, window, cx| {
        type_into(window, "settings-knowledge-path-input", "/tmp/notes", cx);
        window.click("settings-knowledge-semantic-toggle", cx);
        window.render_frame(cx);
        type_into(
            window,
            "settings-knowledge-embed-endpoint-input",
            "http://127.0.0.1:9999/v1",
            cx,
        );
        type_into(
            window,
            "settings-knowledge-embed-model-input",
            "embed-x",
            cx,
        );
        type_into(window, "settings-import-auto-input", "/tmp/chats.json", cx);
        type_into(window, "settings-import-config-input", "/tmp/app.json", cx);
        type_into(window, "settings-export-path-input", "/tmp/out.md", cx);
        render_again(window, cx);
        window.click("settings-knowledge-embed-save-btn", cx);
        window.click("settings-knowledge-add-btn", cx);
        window.click("settings-import-auto-btn", cx);
        window.click("settings-import-config-btn", cx);
        window.click("export-md-btn", cx);
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::SavePreferences { preferences, .. }
            if preferences.knowledge_embeddings.endpoint_url == "http://127.0.0.1:9999/v1"
                && preferences.knowledge_embeddings.model == "embed-x"
    )));
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, AppCommand::AddKnowledgeFolder { path } if path == "/tmp/notes"))
    );
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::ImportAuto { source_path, .. } if source_path == "/tmp/chats.json"
    )));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::ImportExternalConfig { source_path, .. } if source_path == "/tmp/app.json"
    )));
    assert!(commands.iter().any(|c| matches!(
        c,
        AppCommand::ExportConversation { destination_path, .. }
            if destination_path == "/tmp/out.md"
    )));
}
