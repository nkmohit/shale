use super::helpers::{mod_shortcut, mount_window};
use super::toasts::region_texts;
use super::*;
use shale_core::{ConversationSummary, Folder, MessageId};
use shale_ui::SidebarFocusTarget;

fn alt_mod_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-alt-{key}")
    } else {
        format!("ctrl-alt-{key}")
    }
}

fn shift_mod_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-shift-{key}")
    } else {
        format!("ctrl-shift-{key}")
    }
}

fn summary_for(conv: &Conversation, preview: &str, message_count: usize) -> ConversationSummary {
    ConversationSummary {
        id: conv.id,
        title: conv.title.clone(),
        folder_id: conv.folder_id,
        pinned: conv.pinned,
        archived: conv.archived,
        tags: conv.tags.clone(),
        preset_id: conv.preset_id,
        created_at: conv.created_at,
        updated_at: conv.updated_at,
        message_count,
        preview: Some(preview.to_owned()),
    }
}

struct BranchedFixture {
    state: shale_ui::ShaleUiState,
    conv_id: shale_core::ConversationId,
    folder_id: shale_core::FolderId,
    first_reply_id: MessageId,
    last_reply_id: MessageId,
    last_reply_markdown: &'static str,
    last_code_block: &'static str,
}

fn branched_chat_fixture() -> BranchedFixture {
    let mut state = demo_showcase_state();
    let folder = Folder::new("Work", 0);
    let folder_id = folder.id;
    let mut conv = Conversation::new("Branched chat");
    conv.folder_id = Some(folder_id);
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());

    let user = Message::user(conv_id, None, "Write a helper function");
    let user_id = user.id;
    tree.insert_message(user).expect("insert user message");

    let first_reply = Message::assistant(
        conv_id,
        Some(user_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "First branch:\n```rust\nfn first() -> i32 { 1 }\n```",
        MessageStatus::Complete,
    );
    let first_reply_id = first_reply.id;
    tree.insert_message(first_reply)
        .expect("insert first assistant sibling");

    let last_reply_markdown = "Second branch:\n```rust\nfn first_in_second() {}\n```\n\nThen:\n```rust\nfn second() -> i32 { 2 }\n```";
    let last_code_block = "fn second() -> i32 { 2 }";
    let last_reply = Message::assistant(
        conv_id,
        Some(user_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        last_reply_markdown,
        MessageStatus::Complete,
    );
    let last_reply_id = last_reply.id;
    tree.insert_message(last_reply)
        .expect("insert second assistant sibling");

    state.folders = vec![folder];
    state.conversations = vec![summary_for(&conv, "Second branch", 3)];
    state.active_tree = Some(tree);
    state.invalidate_active_path_cache();
    state.bump_sidebar_generation();

    BranchedFixture {
        state,
        conv_id,
        folder_id,
        first_reply_id,
        last_reply_id,
        last_reply_markdown,
        last_code_block,
    }
}

fn run_palette_command(
    query: &str,
    move_down: bool,
    window: &mut gpui_kit::Window,
    view: &Entity<ShaleRootView>,
    cx: &mut gpui_kit::App,
) {
    window.press(&mod_shortcut("k"), cx);
    let input = view.read(cx).palette_input().clone();
    input.update(cx, |s, cx| s.set_value(query.to_owned(), window, cx));
    window.render_frame(cx);
    if move_down {
        window.press("down", cx);
        window.render_frame(cx);
    }
    window.press("enter", cx);
    window.render_frame(cx);
}

fn palette_labels(
    query: &str,
    window: &mut gpui_kit::Window,
    view: &Entity<ShaleRootView>,
    cx: &mut gpui_kit::App,
) -> Vec<String> {
    if !view.read(cx).state().command_palette_open {
        window.press(&mod_shortcut("k"), cx);
    }
    let input = view.read(cx).palette_input().clone();
    input.update(cx, |s, cx| s.set_value(query.to_owned(), window, cx));
    window.render_frame(cx);
    let mut labels = Vec::new();
    for idx in 0..20 {
        let id = gpui_kit::SharedString::from(format!("palette-row-{idx}"));
        let Some(row) = window.try_find(id) else {
            break;
        };
        if let Some(label) = row.label() {
            labels.push(label.to_owned());
        }
    }
    window.press("escape", cx);
    window.render_frame(cx);
    labels
}

fn clipboard_text(cx: &TestAppContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

#[gpui_kit::test]
fn chat_shortcuts_dispatch_all_new_keybindings_and_emit_expected_effects(cx: &mut TestAppContext) {
    let fixture = branched_chat_fixture();
    let (handle, view, commands) = mount_window(cx, fixture.state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // OpenGlobalSearch: Cmd/Ctrl+Shift+F
        window.press(&shift_mod_shortcut("f"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().global_search_open);

        // FocusComposer: Cmd/Ctrl+L from sidebar search input
        let sidebar_search = view.read(cx).sidebar_search_input().clone();
        sidebar_search.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(
            !view
                .read(cx)
                .composer_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
        window.press(&mod_shortcut("l"), cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .composer_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );

        // CopyLastResponse: Cmd/Ctrl+Shift+Y (empty composer focused by default)
        window.press(&shift_mod_shortcut("y"), cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert_eq!(
        clipboard_text(cx).as_deref(),
        Some(fixture.last_reply_markdown)
    );
    assert!(
        region_texts(handle.into(), &view, cx).0.contains("Copied"),
        "expected LiveRegion announcement for CopyLastResponse"
    );

    cx.update_window(handle.into(), |_, window, cx| {
        // CopyLastCodeBlock: Cmd/Ctrl+Shift+K
        window.press(&shift_mod_shortcut("k"), cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert_eq!(clipboard_text(cx).as_deref(), Some(fixture.last_code_block));
    assert!(
        region_texts(handle.into(), &view, cx)
            .0
            .contains("Copied code block"),
        "expected LiveRegion announcement for CopyLastCodeBlock"
    );

    cx.update_window(handle.into(), |_, window, cx| {
        commands.lock().unwrap().clear();

        // PrevSiblingBranch: Cmd/Ctrl+Alt+Left (2/2 -> 1/2)
        window.press(&alt_mod_shortcut("left"), cx);
        window.render_frame(cx);
        assert!(matches!(
            commands.lock().unwrap().as_slice(),
            [AppCommand::SwitchBranch {
                conversation_id,
                message_id,
                delta: -1,
            }] if *conversation_id == fixture.conv_id && *message_id == fixture.last_reply_id
        ));

        // PrevSiblingBranch again at 1/2 emits nothing
        commands.lock().unwrap().clear();
        window.press(&alt_mod_shortcut("left"), cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());

        // NextSiblingBranch: Cmd/Ctrl+Alt+Right (1/2 -> 2/2)
        window.press(&alt_mod_shortcut("right"), cx);
        window.render_frame(cx);
        assert!(matches!(
            commands.lock().unwrap().as_slice(),
            [AppCommand::SwitchBranch {
                conversation_id,
                message_id,
                delta: 1,
            }] if *conversation_id == fixture.conv_id && *message_id == fixture.first_reply_id
        ));
    })
    .unwrap();

    assert!(
        region_texts(handle.into(), &view, cx)
            .0
            .contains("Branch 2 of 2")
    );

    cx.update_window(handle.into(), |_, window, cx| {
        commands.lock().unwrap().clear();

        // RegenerateLastResponse: Cmd/Ctrl+R
        window.press(&mod_shortcut("r"), cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::Regenerate {
                conversation_id,
                assistant_message_id,
                ..
            } if *conversation_id == fixture.conv_id && *assistant_message_id == fixture.last_reply_id
        )));

        // RenameActiveConversation: F2 expands collapsed sidebar and folder and opens inline rename
        view.update(cx, |v, cx| {
            v.state_mut().sidebar_collapsed = true;
            v.state_mut().collapsed_folders.insert(fixture.folder_id);
            cx.notify();
        });
        window.render_frame(cx);
        window.press("f2", cx);
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert!(!state.sidebar_collapsed);
        assert!(!state.collapsed_folders.contains(&fixture.folder_id));
        assert_eq!(state.renaming_conversation_id, Some(fixture.conv_id));
        let rename_input = view.read(cx).rename_input().clone();
        assert!(rename_input.read(cx).focus_handle(cx).is_focused(window));

        commands.lock().unwrap().clear();
        rename_input.update(cx, |input, cx| {
            input.set_value("Renamed via F2", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
    })
    .unwrap();

    // InputEvent::PressEnter flushes when update_window exits.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::RenameConversation {
                conversation_id,
                title,
            } if *conversation_id == fixture.conv_id && title == "Renamed via F2"
        )));

        // DeleteActiveConversation: Cmd/Ctrl+Shift+Backspace opens confirmation dialog first
        commands.lock().unwrap().clear();
        window.press(&shift_mod_shortcut("backspace"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_delete.is_some());
        assert!(window.try_find("shale-delete-confirm").is_some());
        assert!(commands.lock().unwrap().is_empty());

        // Cancel leaves conversation untouched
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().pending_delete.is_none());
        assert!(commands.lock().unwrap().is_empty());

        // Confirm deletes conversation
        window.press(&shift_mod_shortcut("backspace"), cx);
        window.render_frame(cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::DeleteConversation { conversation_id } if *conversation_id == fixture.conv_id
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_executes_all_new_chat_commands_even_with_draft_in_composer(
    cx: &mut TestAppContext,
) {
    let fixture = branched_chat_fixture();
    let (handle, view, commands) = mount_window(cx, fixture.state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("unsent draft", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);

        // Copy last response
        run_palette_command("Copy last response", false, window, &view, cx);
    })
    .unwrap();

    assert_eq!(
        clipboard_text(cx).as_deref(),
        Some(fixture.last_reply_markdown)
    );
    assert!(region_texts(handle.into(), &view, cx).0.contains("Copied"));

    cx.update_window(handle.into(), |_, window, cx| {
        // Copy last code block
        run_palette_command("Copy last code block", false, window, &view, cx);
    })
    .unwrap();

    assert_eq!(clipboard_text(cx).as_deref(), Some(fixture.last_code_block));
    assert!(
        region_texts(handle.into(), &view, cx)
            .0
            .contains("Copied code block")
    );

    cx.update_window(handle.into(), |_, window, cx| {
        // Previous sibling branch
        commands.lock().unwrap().clear();
        run_palette_command("Previous sibling branch", false, window, &view, cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::SwitchBranch { delta: -1, .. }
        )));

        // Next sibling branch
        commands.lock().unwrap().clear();
        run_palette_command("Next sibling branch", false, window, &view, cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::SwitchBranch { delta: 1, .. }
        )));

        // Regenerate last response
        commands.lock().unwrap().clear();
        run_palette_command("Regenerate last response", false, window, &view, cx);
        assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
            cmd,
            AppCommand::Regenerate {
                conversation_id,
                assistant_message_id,
                ..
            } if *conversation_id == fixture.conv_id && *assistant_message_id == fixture.last_reply_id
        )));

        // Focus composer from sidebar search
        let sidebar_search = view.read(cx).sidebar_search_input().clone();
        sidebar_search.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        run_palette_command("Focus composer", false, window, &view, cx);
        assert!(
            view.read(cx)
                .composer_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );

        // Rename active chat
        run_palette_command("Rename active chat", false, window, &view, cx);
        assert_eq!(
            view.read(cx).state().renaming_conversation_id,
            Some(fixture.conv_id)
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // Delete active chat must NOT be preselected on Enter
        commands.lock().unwrap().clear();
        run_palette_command("Delete active chat", false, window, &view, cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(view.read(cx).state().pending_delete.is_none());
        window.press("escape", cx);
        window.render_frame(cx);

        // Selecting it explicitly with Down + Enter opens confirmation dialog
        run_palette_command("Delete active chat", true, window, &view, cx);
        assert!(view.read(cx).state().pending_delete.is_some());
        assert!(commands.lock().unwrap().is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn chat_shortcuts_respect_input_focus_guards(cx: &mut TestAppContext) {
    let fixture = branched_chat_fixture();
    let (handle, view, commands) = mount_window(cx, fixture.state);
    cx.update(|cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()));
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Guard 1: Composer focused with an active draft
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("draft in progress", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        for key in [
            mod_shortcut("r"),
            shift_mod_shortcut("y"),
            shift_mod_shortcut("k"),
            alt_mod_shortcut("left"),
            alt_mod_shortcut("right"),
            "f2".to_owned(),
            shift_mod_shortcut("backspace"),
        ] {
            window.press(&key, cx);
        }
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());

        // Guard 2: Non-composer input focused (sidebar search, even when empty)
        let sidebar_search = view.read(cx).sidebar_search_input().clone();
        sidebar_search.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        for key in [
            mod_shortcut("r"),
            shift_mod_shortcut("y"),
            shift_mod_shortcut("k"),
            alt_mod_shortcut("left"),
            alt_mod_shortcut("right"),
            "f2".to_owned(),
            shift_mod_shortcut("backspace"),
        ] {
            window.press(&key, cx);
        }
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());
    })
    .unwrap();

    assert_eq!(clipboard_text(cx).as_deref(), Some("sentinel"));
}

#[gpui_kit::test]
fn chat_shortcuts_guard_empty_no_reply_and_streaming_states(cx: &mut TestAppContext) {
    // 1) No active conversation
    let mut empty = demo_showcase_state();
    empty.conversations.clear();
    empty.active_tree = None;
    let (handle, view, commands) = mount_window(cx, empty);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        for key in [
            mod_shortcut("r"),
            shift_mod_shortcut("y"),
            shift_mod_shortcut("k"),
            alt_mod_shortcut("left"),
            alt_mod_shortcut("right"),
            "f2".to_owned(),
            shift_mod_shortcut("backspace"),
        ] {
            window.press(&key, cx);
        }
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());
        for label in [
            "Regenerate last response",
            "Copy last response",
            "Copy last code block",
            "Previous sibling branch",
            "Next sibling branch",
            "Rename active chat",
            "Delete active chat",
        ] {
            assert!(
                !palette_labels(label, window, &view, cx).contains(&label.to_owned()),
                "palette should hide {label} with no active chat"
            );
        }
        window.remove_window();
    })
    .unwrap();

    // 2) User message only (no assistant reply yet)
    let mut user_only = demo_showcase_state();
    let conv = Conversation::new("User only");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());
    tree.insert_message(Message::user(conv_id, None, "Hello?"))
        .expect("insert user message");
    user_only.conversations = vec![summary_for(&conv, "Hello?", 1)];
    user_only.active_tree = Some(tree);
    let (handle, view, commands) = mount_window(cx, user_only);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        for key in [
            mod_shortcut("r"),
            shift_mod_shortcut("y"),
            shift_mod_shortcut("k"),
            alt_mod_shortcut("left"),
            alt_mod_shortcut("right"),
        ] {
            window.press(&key, cx);
        }
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        for hidden in [
            "Regenerate last response",
            "Copy last response",
            "Copy last code block",
            "Previous sibling branch",
            "Next sibling branch",
        ] {
            assert!(
                !palette_labels(hidden, window, &view, cx).contains(&hidden.to_owned()),
                "palette should hide {hidden} without assistant reply"
            );
        }
        for shown in ["Rename active chat", "Delete active chat"] {
            assert!(
                palette_labels(shown, window, &view, cx).contains(&shown.to_owned()),
                "palette should show {shown} for active chat"
            );
        }
        window.remove_window();
    })
    .unwrap();

    // 3) Streaming assistant reply blocks RegenerateLastResponse
    let mut streaming = demo_showcase_state();
    let conv = Conversation::new("Streaming");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());
    let user = Message::user(conv_id, None, "Stream please");
    let user_id = user.id;
    tree.insert_message(user).expect("insert user message");
    tree.insert_message(Message::assistant(
        conv_id,
        Some(user_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Partial...",
        MessageStatus::Streaming,
    ))
    .expect("insert streaming reply");
    streaming.conversations = vec![summary_for(&conv, "Partial...", 2)];
    streaming.active_tree = Some(tree);
    let (handle, view, commands) = mount_window(cx, streaming);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("r"), cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Reply in progress")
        );
        assert!(
            !palette_labels("Regenerate last response", window, &view, cx)
                .contains(&"Regenerate last response".to_owned())
        );
        window.remove_window();
    })
    .unwrap();
}

#[gpui_kit::test]
fn copy_last_code_block_falls_back_to_previous_assistant_message(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = Conversation::new("Code fallback");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());
    let u1 = Message::user(conv_id, None, "Show code");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert u1");
    let a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "```py\na = 1\n```\n```py\nb = 2\n```",
        MessageStatus::Complete,
    );
    let a1_id = a1.id;
    tree.insert_message(a1).expect("insert a1");
    let u2 = Message::user(conv_id, Some(a1_id), "Explain it");
    let u2_id = u2.id;
    tree.insert_message(u2).expect("insert u2");
    tree.insert_message(Message::assistant(
        conv_id,
        Some(u2_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "No code block in this follow-up explanation.",
        MessageStatus::Complete,
    ))
    .expect("insert a2");
    state.conversations = vec![summary_for(&conv, "Code", 4)];
    state.active_tree = Some(tree);

    let (handle, _view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&shift_mod_shortcut("k"), cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(clipboard_text(cx).as_deref(), Some("b = 2"));
}

#[gpui_kit::test]
fn switch_last_sibling_branch_announces_switched_node_not_nested_branch(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = Conversation::new("Nested branch chat");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());

    let u1 = Message::user(conv_id, None, "Prompt");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert u1");

    // Sibling A (1 of 2) contains a deeper 3-way branch.
    let sibling_a = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sibling A",
        MessageStatus::Complete,
    );
    let sibling_a_id = sibling_a.id;
    tree.insert_message(sibling_a).expect("insert sibling A");

    let u2 = Message::user(conv_id, Some(sibling_a_id), "Follow-up");
    let u2_id = u2.id;
    tree.insert_message(u2).expect("insert u2");
    for label in ["Nested 1", "Nested 2", "Nested 3"] {
        tree.insert_message(Message::assistant(
            conv_id,
            Some(u2_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            label,
            MessageStatus::Complete,
        ))
        .expect("insert nested reply");
    }

    // Sibling B (2 of 2) has no child branches and starts active.
    let sibling_b = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sibling B",
        MessageStatus::Complete,
    );
    let sibling_b_id = sibling_b.id;
    tree.insert_message(sibling_b).expect("insert sibling B");

    state.conversations = vec![summary_for(&conv, "Sibling B", 3)];
    state.active_tree = Some(tree);
    state.invalidate_active_path_cache();

    let (handle, view, commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.press(&alt_mod_shortcut("left"), cx);
        window.render_frame(cx);
        assert!(matches!(
            commands.lock().unwrap().as_slice(),
            [AppCommand::SwitchBranch {
                conversation_id,
                message_id,
                delta: -1,
            }] if *conversation_id == conv_id && *message_id == sibling_b_id
        ));
    })
    .unwrap();

    let live_text = region_texts(handle.into(), &view, cx).0;
    assert!(
        live_text.contains("Branch 1 of 2"),
        "expected switched sibling announcement 'Branch 1 of 2', got {live_text:?}"
    );
    assert!(
        !live_text.contains("Branch 3 of 3"),
        "must not announce deeper nested branch, got {live_text:?}"
    );
}

#[gpui_kit::test]
fn f2_renames_focused_sidebar_folder_while_palette_renames_active_chat(cx: &mut TestAppContext) {
    let fixture = branched_chat_fixture();
    let (handle, view, _commands) = mount_window(cx, fixture.state);

    let focus_folder = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        view.update(cx, |v, cx| {
            v.sidebar_search_input()
                .clone()
                .update(cx, |input, cx| input.focus(window, cx));
            v.state_mut()
                .focus_sidebar_row(shale_ui::SidebarFocusTarget::Folder(fixture.folder_id));
            cx.notify();
        });
        window.render_frame(cx);
        // Escape from sidebar search moves keyboard focus onto the sidebar list rows.
        window.press("escape", cx);
        window.render_frame(cx);
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        focus_folder(window, cx);

        // Pressing F2 with a sidebar folder focused must rename the folder, not the active chat.
        window.press("f2", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().renaming_folder_id,
            Some(fixture.folder_id)
        );
        assert_eq!(view.read(cx).state().renaming_conversation_id, None);
        window.press("escape", cx);
        window.render_frame(cx);

        // Command Palette "Rename active chat" still targets the active chat even when a folder is focused.
        focus_folder(window, cx);
        run_palette_command("Rename active chat", false, window, &view, cx);
        assert_eq!(
            view.read(cx).state().renaming_conversation_id,
            Some(fixture.conv_id)
        );
        assert_eq!(view.read(cx).state().renaming_folder_id, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn chat_shortcuts_are_blocked_by_non_input_modal_overlays_and_standalone_quick_ask(
    cx: &mut TestAppContext,
) {
    let fixture = branched_chat_fixture();
    let (handle, view, commands) = mount_window(cx, fixture.state);
    cx.update(|cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()));
    });

    let press_all = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        for key in [
            mod_shortcut("r"),
            shift_mod_shortcut("y"),
            shift_mod_shortcut("k"),
            alt_mod_shortcut("left"),
            alt_mod_shortcut("right"),
            "f2".to_owned(),
            shift_mod_shortcut("backspace"),
        ] {
            window.press(&key, cx);
        }
        window.render_frame(cx);
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1) Keyboard cheat sheet overlay (focuses dialog_overlay_focus, not an Input)
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().keyboard_cheatsheet_open);
        commands.lock().unwrap().clear();
        press_all(window, cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());
        window.press("escape", cx);
        window.render_frame(cx);

        // 2) Notification history overlay (focuses dialog_overlay_focus, not an Input)
        view.update(cx, |v, cx| v.open_notification_history(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().notification_history_open);
        commands.lock().unwrap().clear();
        press_all(window, cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());
        window.press("escape", cx);
        window.render_frame(cx);

        // 3) Delete confirmation modal (focuses delete_confirm_cancel_focus, not an Input)
        window.press(&shift_mod_shortcut("backspace"), cx);
        window.render_frame(cx);
        let original_pending = view.read(cx).state().pending_delete.clone();
        assert!(original_pending.is_some());
        commands.lock().unwrap().clear();
        press_all(window, cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert_eq!(view.read(cx).state().pending_delete, original_pending);
        window.press("escape", cx);
        window.render_frame(cx);

        // 4) Standalone Quick Ask mode blocks all chat-level shortcuts
        view.update(cx, |v, cx| {
            v.state_mut().standalone_quick_ask = true;
            cx.notify();
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        press_all(window, cx);
        assert!(commands.lock().unwrap().is_empty());
        assert!(view.read(cx).state().renaming_conversation_id.is_none());
        assert!(view.read(cx).state().pending_delete.is_none());
    })
    .unwrap();

    assert_eq!(clipboard_text(cx).as_deref(), Some("sentinel"));
}

#[gpui_kit::test]
fn copy_last_code_block_skips_empty_block_and_keeps_cut_off_list_fence(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = Conversation::new("Empty and cancelled fence");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv.clone());
    let u1 = Message::user(conv_id, None, "First");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert u1");
    let a1 = Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "1. Step\n   ```sh\n   echo kept\n\nunindented",
        MessageStatus::Cancelled,
    );
    let a1_id = a1.id;
    tree.insert_message(a1).expect("insert a1");
    let u2 = Message::user(conv_id, Some(a1_id), "Second");
    let u2_id = u2.id;
    tree.insert_message(u2).expect("insert u2");
    tree.insert_message(Message::assistant(
        conv_id,
        Some(u2_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "```rust\n```",
        MessageStatus::Complete,
    ))
    .expect("insert a2");
    state.conversations = vec![summary_for(&conv, "Code", 4)];
    state.active_tree = Some(tree);

    let (handle, _view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&shift_mod_shortcut("k"), cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(
        clipboard_text(cx).as_deref(),
        Some("   echo kept\n\nunindented")
    );
}

#[gpui_kit::test]
fn command_palette_discovers_and_runs_arena_inspector_and_sidebar_organization_actions(
    cx: &mut TestAppContext,
) {
    let mut fixture = branched_chat_fixture();
    let f_alpha = Folder::new("Alpha", 0);
    let f_beta = Folder::new("Beta", 1);
    let f_gamma = Folder::new("Gamma", 2);
    let conv2 = Conversation::new("Second chat");
    fixture.state.folders = vec![f_alpha.clone(), f_beta.clone(), f_gamma.clone()];
    fixture
        .state
        .conversations
        .push(summary_for(&conv2, "Hi", 1));
    fixture.state.inspector_collapsed = true;
    fixture.state.inspector_tab = shale_ui::state::InspectorTab::Overview;
    fixture.state.bump_sidebar_generation();

    let (handle, view, commands) = mount_window(cx, fixture.state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Arena blind mode commands are hidden in Chat, discovered & executed in Arena.
        let chat_blind_labels = palette_labels("blind", window, &view, cx);
        assert!(
            !chat_blind_labels
                .iter()
                .any(|l| l == "Toggle Arena blind mode"),
            "Arena blind mode must be hidden outside Arena: {chat_blind_labels:?}"
        );

        let cols = vec![
            shale_core::ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                shale_core::ModelParams::default(),
            ),
            shale_core::ArenaColumn::new(
                ProviderKind::OpenAi,
                "gpt-5.4",
                shale_core::ModelParams::default(),
            ),
        ];
        let session = shale_core::ArenaSession::new("Compare models", cols).expect("arena session");
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Arena, window, cx);
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let arena_blind_labels = palette_labels("Toggle Arena blind mode", window, &view, cx);
        assert!(
            arena_blind_labels
                .iter()
                .any(|l| l == "Toggle Arena blind mode"),
            "expected Toggle Arena blind mode in Arena palette: {arena_blind_labels:?}"
        );
        // Reveal is hidden before blind mode is enabled.
        let before_reveal = palette_labels("Reveal Arena models", window, &view, cx);
        assert!(
            !before_reveal.iter().any(|l| l == "Reveal Arena models"),
            "Reveal Arena models should be hidden when identities are not hidden: {before_reveal:?}"
        );

        run_palette_command("Toggle Arena blind mode", false, window, &view, cx);
        assert!(view.read(cx).state().arena_blind_mode);
        assert!(view.read(cx).state().is_arena_blind_hidden());

        let reveal_labels = palette_labels("Reveal Arena models", window, &view, cx);
        assert!(
            reveal_labels.iter().any(|l| l == "Reveal Arena models"),
            "Reveal Arena models must appear while blind identities are hidden: {reveal_labels:?}"
        );
        run_palette_command("Reveal Arena models", false, window, &view, cx);
        assert!(!view.read(cx).state().is_arena_blind_hidden());

        let after_reveal = palette_labels("Reveal Arena models", window, &view, cx);
        assert!(
            !after_reveal.iter().any(|l| l == "Reveal Arena models"),
            "Reveal Arena models should hide again after reveal: {after_reveal:?}"
        );

        // 2. Open Inspector Request tab expands collapsed Inspector, switches tab, and loads snapshot.
        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        commands.lock().unwrap().clear();

        let request_labels = palette_labels("Open Inspector Request tab", window, &view, cx);
        assert!(
            request_labels
                .iter()
                .any(|l| l == "Open Inspector Request tab"),
            "expected Open Inspector Request tab in Chat palette: {request_labels:?}"
        );
        run_palette_command("Open Inspector Request tab", false, window, &view, cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert_eq!(
            view.read(cx).state().inspector_tab,
            shale_ui::state::InspectorTab::Request
        );
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::LoadMessageRequest {
                    conversation_id,
                    message_id,
                    ..
                } if *conversation_id == fixture.conv_id && *message_id == fixture.last_reply_id
            )),
            "Open Inspector Request tab must request the active message's redacted snapshot"
        );

        // 3. Archive / unarchive active chat via Command Palette.
        commands.lock().unwrap().clear();
        let archive_labels = palette_labels("Archive / unarchive active chat", window, &view, cx);
        assert!(
            archive_labels
                .iter()
                .any(|l| l == "Archive / unarchive active chat"),
            "{archive_labels:?}"
        );
        run_palette_command("Archive / unarchive active chat", false, window, &view, cx);
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .find(|c| c.id == fixture.conv_id)
                .is_some_and(|c| c.archived)
        );
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::ArchiveConversation {
                conversation_id,
                archived: true
            } if *conversation_id == fixture.conv_id
        )));

        // 4. Toggle archived filter via Command Palette.
        assert!(!view.read(cx).state().show_archived);
        let filter_labels = palette_labels("Toggle archived filter", window, &view, cx);
        assert!(
            filter_labels.iter().any(|l| l == "Toggle archived filter"),
            "{filter_labels:?}"
        );
        run_palette_command("Toggle archived filter", false, window, &view, cx);
        assert!(view.read(cx).state().show_archived);

        // Unarchive active chat via Command Palette again.
        commands.lock().unwrap().clear();
        run_palette_command("Archive / unarchive active chat", false, window, &view, cx);
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .find(|c| c.id == fixture.conv_id)
                .is_some_and(|c| !c.archived)
        );
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::ArchiveConversation {
                conversation_id,
                archived: false
            } if *conversation_id == fixture.conv_id
        )));

        // 5. Tag active chat via Command Palette opens inline tag editor and focuses input.
        let tag_labels = palette_labels("Tag active chat", window, &view, cx);
        assert!(
            tag_labels.iter().any(|l| l == "Tag active chat"),
            "{tag_labels:?}"
        );
        run_palette_command("Tag active chat", false, window, &view, cx);
        assert_eq!(
            view.read(cx).state().tagging_conversation_id,
            Some(fixture.conv_id)
        );
        assert!(
            view.read(cx)
                .tag_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 6. Select all visible chats via Command Palette selects every visible chat.
        let select_labels = palette_labels("Select all visible chats", window, &view, cx);
        assert!(
            select_labels
                .iter()
                .any(|l| l == "Select all visible chats"),
            "{select_labels:?}"
        );
        run_palette_command("Select all visible chats", false, window, &view, cx);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());

        // 7. Folder move Up / Down / Indent / Outdent discovery & execution via Command Palette.
        view.update(cx, |v, cx| {
            v.state_mut().sidebar_focus = Some(SidebarFocusTarget::Folder(f_alpha.id));
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            palette_labels("Move folder down", window, &view, cx)
                .iter()
                .any(|l| l == "Move folder down")
        );
        assert!(
            !palette_labels("Move folder up", window, &view, cx)
                .iter()
                .any(|l| l == "Move folder up"),
            "top folder cannot move up"
        );

        commands.lock().unwrap().clear();
        run_palette_command("Move folder down", false, window, &view, cx);
        let order: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(order, vec![f_beta.id, f_alpha.id, f_gamma.id]);
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::ReorderFolders { .. }))
        );

        assert!(
            palette_labels("Indent folder", window, &view, cx)
                .iter()
                .any(|l| l == "Indent folder")
        );
        commands.lock().unwrap().clear();
        run_palette_command("Indent folder", false, window, &view, cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == f_alpha.id)
                .and_then(|f| f.parent_id),
            Some(f_beta.id)
        );
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::MoveFolder {
                folder_id,
                parent_id: Some(pid)
            } if *folder_id == f_alpha.id && *pid == f_beta.id
        )));

        assert!(
            palette_labels("Outdent folder", window, &view, cx)
                .iter()
                .any(|l| l == "Outdent folder")
        );
        commands.lock().unwrap().clear();
        run_palette_command("Outdent folder", false, window, &view, cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == f_alpha.id)
                .and_then(|f| f.parent_id),
            None
        );

        assert!(
            palette_labels("Move folder up", window, &view, cx)
                .iter()
                .any(|l| l == "Move folder up")
        );
        run_palette_command("Move folder up", false, window, &view, cx);
        let order: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(order, vec![f_alpha.id, f_beta.id, f_gamma.id]);
    })
    .unwrap();
}
