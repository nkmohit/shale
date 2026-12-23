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
            "files on disk are not changed",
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
