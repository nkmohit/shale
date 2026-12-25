use super::helpers::*;
use super::*;

fn is_delete(cmd: &AppCommand) -> bool {
    matches!(
        cmd,
        AppCommand::DeleteConversation { .. }
            | AppCommand::DeleteApiKey { .. }
            | AppCommand::DeleteProviderConfig { .. }
            | AppCommand::DeletePreset { .. }
            | AppCommand::DeletePromptTemplate { .. }
            | AppCommand::RemoveKnowledgeFolder { .. }
            | AppCommand::DeleteMcpServer { .. }
    )
}

/// Settings tab, delete button, text expected in the dialog, and matcher for the emitted command.
type DeleteCase = (&'static str, String, &'static str, fn(&AppCommand) -> bool);

fn deletes(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<AppCommand> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| is_delete(c))
        .cloned()
        .collect()
}

fn dialog_message(window: &mut gpui_kit::Window) -> String {
    window
        .find("delete-confirm-message")
        .label()
        .expect("dialog message is exposed to the accessibility tree")
        .to_string()
}

#[gpui_kit::test]
fn deleting_the_open_thread_waits_for_confirmation(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let state = view.read(cx).state();
        let tree = state.active_tree.as_ref().expect("open thread");
        let conv_id = tree.conversation().id;
        let title = tree.conversation().title.clone();
        let (messages, branches) = (tree.len(), tree.branch_count());
        assert!(branches > 1, "demo thread is branched");
        let row = state
            .visible_sidebar_conversation_ids()
            .iter()
            .position(|id| *id == conv_id)
            .unwrap();
        let row_id = gpui_kit::SharedString::from(format!("sidebar-thread-{row}"));
        let menu_id = gpui_kit::SharedString::from(format!("sidebar-thread-menu-{row}"));
        window.hover(row_id, cx);
        window.click(menu_id, cx);

        // One click only opens a dialog naming the thread and what would be lost.
        window.click("thread-action-delete", cx);
        assert!(deletes(&commands).is_empty());
        assert!(view.read(cx).state().active_tree.is_some());
        let message = dialog_message(window);
        assert!(message.contains(&title), "{message}");
        assert!(
            message.contains(&format!("{messages} messages across {branches} branches")),
            "{message}"
        );

        // Cancel is focused, so Enter keeps the thread, as do Escape and the Cancel button.
        window.press("enter", cx);
        assert!(view.read(cx).state().pending_delete.is_none());
        window.click("thread-action-delete", cx);
        window.press("escape", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        window.click("thread-action-delete", cx);
        window.click("delete-confirm-cancel", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .any(|c| c.id == conv_id)
        );

        // Workspace shortcuts do nothing behind the dialog, and Tab stays inside it.
        window.click("thread-action-delete", cx);
        window.press(&mod_shortcut("k"), cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert!(view.read(cx).state().pending_delete.is_some());
        window.press("tab", cx);
        window.press("tab", cx);
        window.press("tab", cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().pending_delete.is_none());
        assert!(view.read(cx).state().active_tree.is_none());
        let emitted = deletes(&commands);
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            AppCommand::DeleteConversation { conversation_id } if *conversation_id == conv_id
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn deleting_a_closed_thread_asks_the_engine_for_its_branch_count(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let conv_id = view.read(cx).state().visible_sidebar_conversation_ids()[0];
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-delete", cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::CountConversationBranches { conversation_id } if *conversation_id == conv_id
        )));
        assert!(!dialog_message(window).contains("branch"));

        // Counts for another thread are ignored.
        for (id, branch_count) in [(shale_core::ConversationId::new(), 9), (conv_id, 3)] {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationBranchesCounted {
                        conversation_id: id,
                        branch_count,
                    },
                    window,
                    cx,
                );
            });
        }
        window.render_frame(cx);
        assert!(dialog_message(window).contains("across 3 branches"));

        // The thread disappears in another window: there is nothing left to confirm.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationDeleted {
                    conversation_id: conv_id,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_deletes_wait_for_confirmation(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let mut groq = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    groq.display_name = "Groq".into();
    groq.base_url = "https://api.groq.com/openai/v1".into();
    state.configured_provider_ids.push(groq.id);
    // First in the list, so its card is on screen without scrolling.
    state.providers.insert(0, groq);
    let (handle, view, commands) = mount_window(cx, state);

    let cases: Vec<DeleteCase> = vec![
        (
            "settings-nav-MCP Servers",
            "settings-mcp-delete-0".into(),
            "secrets will be removed from the OS keychain",
            |c| matches!(c, AppCommand::DeleteMcpServer { .. }),
        ),
        (
            "settings-nav-Presets",
            "settings-delete-preset-0".into(),
            "preset",
            |c| matches!(c, AppCommand::DeletePreset { .. }),
        ),
        (
            "settings-nav-Prompts",
            "settings-delete-prompt-0".into(),
            "prompt template",
            |c| matches!(c, AppCommand::DeletePromptTemplate { .. }),
        ),
        (
            "settings-nav-Data",
            "settings-knowledge-remove-0".into(),
            "Your own files stay where they are",
            |c| matches!(c, AppCommand::RemoveKnowledgeFolder { .. }),
        ),
        (
            "settings-nav-Providers",
            "provider-delete-key-Groq-0".into(),
            "Groq",
            |c| matches!(c, AppCommand::DeleteApiKey { .. }),
        ),
        (
            "settings-nav-Providers",
            "provider-delete-config-Groq-0".into(),
            "stays in the OS keychain",
            |c| matches!(c, AppCommand::DeleteProviderConfig { .. }),
        ),
    ];

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        for (nav, button, expected_text, matches_command) in cases {
            commands.lock().unwrap().clear();
            window.click(nav, cx);
            let button = gpui_kit::SharedString::from(button);

            window.click(button.clone(), cx);
            let message = dialog_message(window);
            assert!(message.contains(expected_text), "{button}: {message}");
            window.press("escape", cx);
            assert!(view.read(cx).state().pending_delete.is_none());
            assert!(deletes(&commands).is_empty(), "{button} deleted on click");

            window.click(button.clone(), cx);
            window.click("delete-confirm-accept", cx);
            let emitted = deletes(&commands);
            assert_eq!(emitted.len(), 1, "{button}");
            assert!(matches_command(&emitted[0]), "{button}: {emitted:?}");
        }
    })
    .unwrap();
}

/// Opens provider settings with a removable provider in the second row, right column, so that its
/// card can be scrolled up under the delete dialog.
fn removable_provider_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = true;
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Providers;
    let mut groq = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    groq.display_name = "Groq".into();
    groq.base_url = "https://api.groq.com/openai/v1".into();
    state.providers.insert(3, groq);
    state
}

/// The first click opens the dialog, so the second one can land on its confirm button.
#[gpui_kit::test]
fn double_click_on_a_delete_button_does_not_press_the_confirm_button_under_it(
    cx: &mut TestAppContext,
) {
    const DELETE_BUTTON: &str = "provider-delete-config-Groq-3";
    // Bounds of the delete button, and of the confirm button that its dialog shows.
    let measure = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        window.render_frame(cx);
        scroll_settings_until_visible(window, DELETE_BUTTON, cx);
        window.click(DELETE_BUTTON, cx);
        let accept = window.find("delete-confirm-accept").bounds();
        window.press("escape", cx);
        (window.find(DELETE_BUTTON).bounds(), accept)
    };

    // Settings content is aligned to the left and the dialog is centered, so the window width
    // decides whether the two buttons line up. Derive it, because text widths differ by platform.
    let (handle, _, _) = mount_window(cx, removable_provider_state());
    let (delete, accept) = cx
        .update_window(handle.into(), |_, window, cx| measure(window, cx))
        .unwrap();
    let window_width = px(1440.) - (accept.center().x - delete.center().x) * 2.;

    // A low window leaves enough room to scroll the delete button up to the confirm button.
    let (handle, view, commands) =
        mount_window_with_size(cx, removable_provider_state(), size(window_width, px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        let (delete, accept) = measure(window, cx);
        window.scroll(
            "settings-content-pane",
            gpui_kit::ScrollDelta::Pixels(point(px(0.), accept.center().y - delete.center().y)),
            cx,
        );
        let delete = window.find(DELETE_BUTTON).bounds();
        let overlap = delete.intersect(&accept);
        assert!(
            overlap.size.width > px(2.) && overlap.size.height > px(2.),
            "the buttons must overlap: delete {delete:?}, confirm {accept:?}"
        );

        window.click_with_options(
            DELETE_BUTTON,
            gpui_kit::test::ClickOptions::new()
                .with_offset(overlap.center() - delete.origin)
                .with_count(2),
            cx,
        );
        assert!(deletes(&commands).is_empty(), "double-click deleted");
        assert!(view.read(cx).state().pending_delete.is_some());
        assert!(
            window
                .find("delete-confirm-accept")
                .bounds()
                .contains(&overlap.center()),
            "the second click must land on the confirm button"
        );

        // A separate single click still confirms.
        window.click("delete-confirm-accept", cx);
        assert!(matches!(
            deletes(&commands).as_slice(),
            [AppCommand::DeleteProviderConfig { .. }]
        ));
    })
    .unwrap();
}

/// The global shortcut arrives as a core event, so it reaches the window whatever overlay is open.
fn trigger_global_quick_ask(
    view: &Entity<ShaleRootView>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    view.update(cx, |v, cx| {
        v.apply_core_event(CoreEvent::QuickAskTriggered, window, cx);
    });
    window.render_frame(cx);
    assert!(view.read(cx).state().quick_ask_open);
}

#[gpui_kit::test]
fn global_quick_ask_over_the_delete_dialog_returns_focus_to_the_delete_button(
    cx: &mut TestAppContext,
) {
    // `true` moves focus to the dialog's Delete button first; `false` leaves it on Cancel.
    for focus_accept_button in [false, true] {
        let (handle, view, commands) = mount_window(cx, demo_showcase_state());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.hover("sidebar-thread-0", cx);
            window.click("sidebar-thread-menu-0", cx);
            window.click("thread-action-delete", cx);
            if focus_accept_button {
                window.press("tab", cx);
            }

            trigger_global_quick_ask(&view, window, cx);
            assert!(view.read(cx).state().pending_delete.is_none());
            assert!(window.try_find("shale-delete-confirm").is_none());

            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!view.read(cx).state().quick_ask_open);
            assert!(deletes(&commands).is_empty());
            window.press(&mod_shortcut("k"), cx);
            assert!(
                view.read(cx).state().command_palette_open,
                "shortcuts must work after Quick Ask replaced the delete dialog"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn shortcuts_work_after_global_quick_ask_replaces_any_other_overlay(cx: &mut TestAppContext) {
    type OpenOverlay =
        fn(&mut ShaleRootView, &mut gpui_kit::Window, &mut gpui_kit::Context<ShaleRootView>);
    let overlays: [(&str, OpenOverlay); 5] = [
        ("shale-command-palette", |v, window, cx| {
            v.open_command_palette(window, cx);
        }),
        ("model-picker-popover", |v, window, cx| {
            v.open_model_picker(shale_ui::ModelPickerTarget::ActiveChat, window, cx);
        }),
        ("shale-global-search", |v, window, cx| {
            v.open_global_search(window, cx);
        }),
        ("shale-keyboard-cheatsheet", |v, window, cx| {
            v.toggle_keyboard_cheatsheet(window, cx);
        }),
        ("shale-quick-ask-card", |v, window, cx| {
            v.open_quick_ask(window, cx);
        }),
    ];
    for (overlay_id, open_overlay) in overlays {
        // With and without a Tab press, which may move focus off the overlay's search input.
        for press_tab in [false, true] {
            let (handle, view, _commands) = mount_window(cx, demo_showcase_state());
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                view.update(cx, |v, cx| open_overlay(v, window, cx));
                window.render_frame(cx);
                assert!(window.try_find(overlay_id).is_some(), "{overlay_id}");
                if press_tab {
                    window.press("tab", cx);
                }

                trigger_global_quick_ask(&view, window, cx);
                window.press("escape", cx);
                window.render_frame(cx);
                assert!(!view.read(cx).state().quick_ask_open, "{overlay_id}");
                window.press(&mod_shortcut("k"), cx);
                assert!(
                    view.read(cx).state().command_palette_open,
                    "{overlay_id}, Tab pressed: {press_tab}"
                );
            })
            .unwrap();
        }
    }
}

/// Menu bar items dispatch their action directly, so the dialog's key context does not stop them.
#[gpui_kit::test]
fn menu_bar_actions_do_not_change_the_workspace_behind_the_delete_dialog(cx: &mut TestAppContext) {
    use shale_ui::actions::{
        OpenSettings, ToggleInspector, ToggleKeyboardCheatSheet, ToggleSidebar,
    };

    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    let actions: [Box<dyn gpui_kit::Action>; 4] = [
        Box::new(OpenSettings),
        Box::new(ToggleInspector),
        Box::new(ToggleKeyboardCheatSheet),
        Box::new(ToggleSidebar),
    ];

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-delete", cx);
        window.render_frame(cx);
        for action in &actions {
            assert!(
                !window.is_action_available(action.as_ref(), cx),
                "{} must be disabled behind the dialog",
                action.name()
            );
        }

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_delete.is_none());
        assert!(deletes(&commands).is_empty());
        for action in &actions {
            assert!(window.is_action_available(action.as_ref(), cx));
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn preset_and_prompt_delete_dialogs_name_the_item_and_close_when_stale(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::Presets;
    let first_preset = state.presets[0].clone();
    let second_preset = state.presets[1].clone();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Preset delete button exposes its exact accessibility label and opens an AlertDialog
        // naming the preset; Enter activates Cancel by default, Tab + Enter confirms.
        assert_eq!(
            window.find("settings-delete-preset-0").label(),
            Some(format!("Delete preset {}", first_preset.name).as_str())
        );
        window.click("settings-delete-preset-0", cx);
        let card = window.find("delete-confirm-focus-trap");
        assert_eq!(card.role(), Some(gpui_kit::Role::AlertDialog));
        assert_eq!(card.label(), Some("Delete preset?"));
        assert!(
            dialog_message(window).contains(&format!("“{}”", first_preset.name)),
            "{}",
            dialog_message(window)
        );
        window.press("enter", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        assert!(
            view.read(cx)
                .state()
                .presets
                .iter()
                .any(|p| p.id == first_preset.id)
        );
        window.click("settings-delete-preset-0", cx);
        window.click("delete-confirm-cancel", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        window.click("settings-delete-preset-0", cx);
        window.press("tab", cx);
        window.press("enter", cx);
        assert!(
            !view
                .read(cx)
                .state()
                .presets
                .iter()
                .any(|p| p.id == first_preset.id)
        );
        assert!(matches!(
            deletes(&commands).as_slice(),
            [AppCommand::DeletePreset { preset_id }] if *preset_id == first_preset.id
        ));
        commands.lock().unwrap().clear();

        // A preset save still in flight keeps the dialog open when an older snapshot arrives,
        // whereas genuine removal in another window closes it and restores shortcuts.
        window.click("settings-edit-preset-0", cx);
        window.click("settings-save-preset-btn", cx);
        let saved_preset = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::SavePreset { preset } if preset.id == second_preset.id => {
                    Some(preset.clone())
                }
                _ => None,
            })
            .expect("SavePreset emitted for edited second preset");
        commands.lock().unwrap().clear();
        window.click("settings-delete-preset-0", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PresetsUpdated {
                    presets: vec![],
                    active_preset_id: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_delete.is_some());
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PresetNotSaved {
                    preset: saved_preset,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::PresetsUpdated {
                    presets: vec![],
                    active_preset_id: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        window.press("escape", cx);

        // Prompt delete mirrors the same naming, keyboard, and accessibility contract.
        window.click("settings-nav-Prompts", cx);
        window.render_frame(cx);
        let first_prompt = view.read(cx).state().prompt_library.all()[0].clone();
        let second_prompt = view.read(cx).state().prompt_library.all()[1].clone();
        assert_eq!(
            window.find("settings-delete-prompt-0").label(),
            Some(format!("Delete prompt {}", first_prompt.command).as_str())
        );
        window.click("settings-delete-prompt-0", cx);
        let card = window.find("delete-confirm-focus-trap");
        assert_eq!(card.role(), Some(gpui_kit::Role::AlertDialog));
        assert_eq!(card.label(), Some("Delete prompt template?"));
        assert!(
            dialog_message(window).contains(&format!("“{}”", first_prompt.command)),
            "{}",
            dialog_message(window)
        );
        window.press("enter", cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        assert!(
            view.read(cx)
                .state()
                .prompt_library
                .get(&first_prompt.command)
                .is_some()
        );
        window.click("settings-delete-prompt-0", cx);
        window.press("tab", cx);
        window.press("enter", cx);
        assert!(
            view.read(cx)
                .state()
                .prompt_library
                .get(&first_prompt.command)
                .is_none()
        );
        assert!(matches!(
            deletes(&commands).as_slice(),
            [AppCommand::DeletePromptTemplate { command }] if *command == first_prompt.command
        ));
        commands.lock().unwrap().clear();

        // If another window replaces the command slug with a different template ID while this
        // dialog is open, close the dialog so confirming cannot delete the replacement template.
        window.click("settings-delete-prompt-0", cx);
        let mut replacement = shale_core::PromptTemplate::new(
            &second_prompt.command,
            "Replacement",
            "Do not delete me.",
        );
        replacement.id = "custom:replacement".into();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PromptTemplatesUpdated {
                    templates: vec![replacement.clone()],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-delete-confirm").is_none());
        assert!(deletes(&commands).is_empty());
        assert_eq!(
            view.read(cx)
                .state()
                .prompt_library
                .get(&second_prompt.command)
                .map(|t| t.id.as_str()),
            Some("custom:replacement")
        );
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
}
