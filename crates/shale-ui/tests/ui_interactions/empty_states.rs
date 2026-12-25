//! Interaction tests for empty states across Settings, Inspector, and Global Search (#680).

use super::helpers::*;
use super::*;

fn sample_knowledge_folder() -> shale_core::KnowledgeFolderSummary {
    shale_core::KnowledgeFolderSummary {
        id: "docs".into(),
        name: "docs".into(),
        root_path: "/tmp/docs".into(),
        enabled: true,
        doc_count: 12,
        chunk_count: 48,
        semantic_chunk_count: None,
        last_indexed_at: None,
        index_report: None,
        index_state: shale_core::KnowledgeIndexState::Ready,
        storage_bytes: Some(4096),
    }
}

fn sample_mcp_server() -> (shale_core::McpServerConfig, shale_core::McpServerStatus) {
    (
        shale_core::McpServerConfig {
            id: "filesystem".into(),
            name: "Filesystem".into(),
            transport: shale_core::McpTransport::Stdio {
                command: "npx".into(),
                args: vec![],
                env: std::collections::BTreeMap::new(),
            },
            enabled: true,
            tool_timeout_secs: None,
        },
        shale_core::McpServerStatus::Connected { tool_count: 2 },
    )
}

#[gpui_kit::test]
fn settings_knowledge_empty_state_offers_folder_picker_and_hides_with_folders(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Data;
    let (handle, view, commands) = mount_window(cx, state);

    assert!(!cx.did_prompt_for_paths());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-knowledge-path-label").label(),
            Some("Folder path")
        );
        assert!(window.try_find("settings-knowledge-empty-state").is_some());
        assert!(window.try_find("settings-knowledge-row-0").is_none());

        window.click("settings-knowledge-choose-folder-btn", cx);
    })
    .unwrap();

    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec!["/tmp/docs".into()])
    });
    cx.run_until_parked();
    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::AddKnowledgeFolder { path } if path == "/tmp/docs"
    )));

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgeFoldersUpdated {
                    folders: vec![sample_knowledge_folder()],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-knowledge-empty-state").is_none());
        assert!(window.try_find("settings-knowledge-row-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn inspector_knowledge_and_mcp_empty_states_link_to_settings_and_hide_when_populated(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.inspector_collapsed = false;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("inspector-knowledge-empty-state").is_some());
        assert!(window.try_find("inspector-mcp-empty-state").is_some());
        assert!(window.try_find("inspector-send-tools-switch").is_none());

        window.click("inspector-open-data-settings-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Data);

        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        window.click("inspector-open-mcp-settings-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Mcp);

        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
            v.apply_core_event(
                CoreEvent::KnowledgeFoldersUpdated {
                    folders: vec![sample_knowledge_folder()],
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::McpServersUpdated {
                    servers: vec![sample_mcp_server()],
                    tools: vec![],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("inspector-knowledge-empty-state").is_none());
        assert!(window.try_find("inspector-mcp-empty-state").is_none());
        assert!(window.try_find("inspector-knowledge-reindex-0").is_some());
        assert!(window.try_find("inspector-send-tools-switch").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn inspector_empty_state_links_fit_at_max_zoom_and_large_prose(cx: &mut TestAppContext) {
    let state = shale_ui::ShaleUiState::default();
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1024.), px(700.)));

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            // Inspector auto-collapses below 1180px unless explicitly opened.
            v.toggle_inspector(window, cx);
            v.set_prose_size_px(20.0, cx);
            v.set_ui_font_scale(1.4, cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);

        let slack = px(0.5);
        let inspector = window.find("shale-inspector").bounds();
        for (btn_id, container_id) in [
            (
                "inspector-open-data-settings-btn",
                "inspector-knowledge-empty-state",
            ),
            (
                "inspector-open-mcp-settings-btn",
                "inspector-mcp-empty-state",
            ),
        ] {
            let btn = window.find(btn_id).bounds();
            let container = window.find(container_id).bounds();
            assert!(
                btn.left() >= container.left() - slack
                    && btn.right() <= container.right() + slack
                    && btn.top() >= container.top() - slack
                    && btn.bottom() <= container.bottom() + slack,
                "{btn_id} {btn:?} overflows {container_id} {container:?}"
            );
            assert!(
                btn.left() >= inspector.left() - slack && btn.right() <= inspector.right() + slack,
                "{btn_id} {btn:?} overflows shale-inspector {inspector:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_presets_empty_state_supports_new_and_restore_and_hides_with_presets(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    state.presets.clear();
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        scroll_settings_until_visible(window, "settings-presets-empty-state", cx);
        assert!(window.try_find("settings-presets-empty-state").is_some());
        assert!(window.try_find("settings-edit-preset-0").is_none());

        scroll_settings_until_visible(window, "settings-presets-empty-new-btn", cx);
        window.click("settings-presets-empty-new-btn", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .new_preset_name_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
        assert!(window.find("settings-preset-name-input").visible());

        scroll_settings_until_visible(window, "settings-presets-empty-restore-btn", cx);
        window.click("settings-presets-empty-restore-btn", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().presets.is_empty());
        assert!(window.try_find("settings-presets-empty-state").is_none());
        assert!(window.try_find("settings-edit-preset-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_prompts_empty_state_supports_new_and_restore_and_hides_with_prompts(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Prompts;
    state.prompt_library = shale_core::PromptLibrary::from_templates(vec![]);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        scroll_settings_until_visible(window, "settings-prompts-empty-state", cx);
        assert!(window.try_find("settings-prompts-empty-state").is_some());
        assert!(window.try_find("settings-edit-prompt-0").is_none());

        scroll_settings_until_visible(window, "settings-prompts-empty-new-btn", cx);
        window.click("settings-prompts-empty-new-btn", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .prompt_cmd_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
        assert!(window.find("settings-prompt-cmd-input").visible());

        scroll_settings_until_visible(window, "settings-prompts-empty-restore-btn", cx);
        window.click("settings-prompts-empty-restore-btn", cx);
        window.render_frame(cx);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::RestoreBuiltinPromptTemplates))
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PromptTemplatesUpdated {
                    templates: vec![shale_core::PromptTemplate::new(
                        "/summary",
                        "Summarize",
                        "Summarize the text.",
                    )],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("settings-prompts-empty-state").is_none());
        assert!(window.try_find("settings-edit-prompt-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_empty_state_distinguishes_empty_query_unmatched_query_and_active_filters(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    let window_id = state.window_id;
    state.search_query.clear();
    let hits = std::mem::take(&mut state.search_hits);
    let (handle, view, commands) = mount_window(cx, state);
    let last_search_seq = || {
        commands.lock().unwrap().iter().rev().find_map(|c| match c {
            AppCommand::SearchConversations { request_seq, .. } => Some(*request_seq),
            _ => None,
        })
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("Search across all chats.")
        );
        assert!(window.try_find("search-clear-filters-btn").is_none());

        // Toggling a filter before typing does not falsely claim no messages matched.
        window.click("search-filter-has-code", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("Type a word or phrase above to search with the current filters.")
        );
        assert!(window.try_find("search-clear-filters-btn").is_some());
        window.click("search-clear-filters-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("Search across all chats.")
        );
        assert!(window.try_find("search-clear-filters-btn").is_none());

        window.click("search-filter-user", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("Type a word or phrase above to search with the current filters.")
        );
        window.click("search-clear-filters-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("Search across all chats.")
        );

        let input = view.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("nomatch", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();
    let seq = last_search_seq().expect("search emitted");

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id,
                    request_seq: seq,
                    query: "nomatch".into(),
                    hits: vec![],
                    elapsed_ms: 1,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("No messages match \"nomatch\".")
        );
        assert!(window.try_find("search-clear-filters-btn").is_none());

        // Has Code filter turns empty state into filter-aware guidance with Clear filters.
        window.click("search-filter-has-code", cx);
        window.render_frame(cx);
        let seq = last_search_seq().expect("filtered search emitted");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id,
                    request_seq: seq,
                    query: "nomatch".into(),
                    hits: vec![],
                    elapsed_ms: 1,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("No messages match with the current filters.")
        );
        assert!(window.try_find("search-clear-filters-btn").is_some());

        window.click("search-clear-filters-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_role_filter.is_none());
        assert!(!view.read(cx).state().global_search_has_code_only);
        let seq = last_search_seq().expect("cleared search emitted");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id,
                    request_seq: seq,
                    query: "nomatch".into(),
                    hits: hits.clone(),
                    elapsed_ms: 1,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("search-no-matches").is_none());
        assert!(window.try_find("search-hit-0").is_some());

        // Role filter alone also triggers filter-aware empty state and Clear filters.
        window.click("search-filter-user", cx);
        window.render_frame(cx);
        let seq = last_search_seq().expect("role-filtered search emitted");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id,
                    request_seq: seq,
                    query: "nomatch".into(),
                    hits: vec![],
                    elapsed_ms: 1,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("search-no-matches").label(),
            Some("No messages match with the current filters.")
        );
        window.click("search-clear-filters-btn", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_role_filter.is_none());
    })
    .unwrap();
}
