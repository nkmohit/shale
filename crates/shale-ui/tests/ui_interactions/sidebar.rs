use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn sidebar_and_inspector_collapse_and_expand(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());
        assert!(window.try_find("shale-inspector").is_none());
        assert!(window.try_find("shale-inspector-collapsed").is_some());

        window.click("toggle-sidebar", cx);
        assert!(view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar-collapsed").is_some());

        window.click("toggle-sidebar", cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());

        window.click("toggle-inspector", cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_some());

        window.click("toggle-inspector", cx);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_keyboard_arrow_navigation_and_enter_opens_thread(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let visible = view.read(cx).state().visible_sidebar_conversation_ids();
        assert!(visible.len() >= 4);

        // Press Down twice, Up once -> moves keyboard focus ring cleanly
        window.press("down", cx);
        let idx1 = view
            .read(cx)
            .state()
            .sidebar_focused_index
            .expect("focused after down");
        window.press("down", cx);
        let idx2 = view
            .read(cx)
            .state()
            .sidebar_focused_index
            .expect("focused after second down");
        assert_eq!(idx2, (idx1 + 1) % visible.len());

        window.press("up", cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(idx1));

        // Press Enter -> emits SelectConversation for that exact thread
        let target_id = visible[idx1];
        window.press("enter", cx);

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == target_id
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_folder_and_conversation_crud_emits_all_typed_commands(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Create folder
        window.click("sidebar-add-folder", cx);
        let folder_input = view.read(cx).new_folder_input().clone();
        folder_input.update(cx, |s, cx| s.set_value("Architecture", window, cx));
        window.render_frame(cx);
        window.click("sidebar-create-folder-confirm", cx);

        // 2. Rename first folder (hover reveals rename/delete buttons via group_hover)
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-rename-0", cx);
        let rename_input = view.read(cx).rename_input().clone();
        rename_input.update(cx, |s, cx| s.set_value("Core Systems", window, cx));
        window.render_frame(cx);
        window.click("sidebar-folder-rename-confirm", cx);

        // 3. Conversation quick actions: Pin/Unpin, Fork, Move to Folder, Rename, Delete
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        assert!(window.try_find("sidebar-thread-action-tray").is_some());
        window.click("thread-action-fork", cx);

        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-pin", cx);

        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-move-folder-0", cx);

        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-rename", cx);
        rename_input.update(cx, |s, cx| s.set_value("Renamed Thread", window, cx));
        window.render_frame(cx);
        window.click("sidebar-rename-confirm", cx);

        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-delete", cx);
        window.click("delete-confirm-accept", cx);

        // 4. Delete folder
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-delete-0", cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CreateFolder { name } if name == "Architecture"))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::RenameFolder { name, .. } if name == "Core Systems"))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteFolder { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::PinConversation { .. }))
    );
    assert!(cmds.iter().any(
        |c| matches!(c, AppCommand::RenameConversation { title, .. } if title == "Renamed Thread")
    ));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::MoveConversationToFolder { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ForkConversation { .. }))
    );
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DeleteConversation { .. }))
    );
}

#[gpui_kit::test]
fn sidebar_click_focuses_list_for_arrow_nav_and_cmd_f_focuses_filter(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Clicking a sidebar row selects it AND moves focus to the sidebar list.
        window.click("sidebar-thread-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));

        // Arrow navigation works immediately after the row click.
        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(1));

        commands.lock().unwrap().clear();
        window.press("enter", cx);
        window.render_frame(cx);
        let visible = view.read(cx).state().visible_sidebar_conversation_ids();
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == visible[1]
        )));

        // While the sidebar has focus, Cmd/Ctrl+F focuses the sidebar filter instead of opening
        // in-chat find.
        window.press(&mod_shortcut("f"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().in_chat_find_open);

        // Esc returns focus to the root view, where Cmd/Ctrl+F opens in-chat find as usual.
        window.press("escape", cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("f"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().in_chat_find_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_inline_inputs_keep_focus_on_arrow_keys(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Anchor sidebar_focused_index on the first thread.
        window.click("sidebar-thread-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));

        // 1. New-folder inline input must keep focus and not move sidebar_focused_index on Up/Down.
        window.click("sidebar-add-folder", cx);
        window.render_frame(cx);
        let new_folder_input = view.read(cx).new_folder_input().clone();
        assert!(view.read(cx).state().creating_folder);
        assert!(
            new_folder_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );

        window.press("down", cx);
        window.press("up", cx);
        window.render_frame(cx);
        assert!(
            new_folder_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            "new_folder_input lost focus on arrow keys"
        );
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));
        window.click("sidebar-create-folder-cancel", cx);
        window.render_frame(cx);

        // 2. Conversation inline rename input must keep focus on Up/Down.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-rename", cx);
        window.render_frame(cx);
        let rename_input = view.read(cx).rename_input().clone();
        assert!(view.read(cx).state().renaming_conversation_id.is_some());
        assert!(rename_input.read(cx).focus_handle(cx).is_focused(window));

        window.press("down", cx);
        window.press("up", cx);
        window.render_frame(cx);
        assert!(
            rename_input.read(cx).focus_handle(cx).is_focused(window),
            "conversation rename_input lost focus on arrow keys"
        );
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));
        window.click("sidebar-rename-cancel", cx);
        window.render_frame(cx);

        // 3. Folder inline rename input must keep focus on Up/Down.
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-rename-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().renaming_folder_id.is_some());
        assert!(rename_input.read(cx).focus_handle(cx).is_focused(window));

        window.press("down", cx);
        window.press("up", cx);
        window.render_frame(cx);
        assert!(
            rename_input.read(cx).focus_handle(cx).is_focused(window),
            "folder rename_input lost focus on arrow keys"
        );
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(0));
    })
    .unwrap();
}

#[gpui_kit::test]
fn escape_dismisses_sidebar_menus_and_inline_edits_before_edit_and_branch(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Enter Edit & Branch mode via Cmd/Ctrl+E.
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        let editing_id = view
            .read(cx)
            .state()
            .editing_message_id
            .expect("expected Edit & Branch mode to be active");
        let original_draft = view.read(cx).composer_input().read(cx).value().to_string();
        assert!(!original_draft.is_empty());

        // 1. Open thread `...` menu while in Edit & Branch mode: Esc closes menu only.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().active_thread_menu_id.is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, None);
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            original_draft.as_str()
        );

        // 2. Open conversation inline rename while in Edit & Branch mode: Esc closes rename only.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-rename", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().renaming_conversation_id.is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().renaming_conversation_id, None);
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            original_draft.as_str()
        );

        // 3. Open new-folder inline input while in Edit & Branch mode: Esc closes folder input only.
        window.click("sidebar-add-folder", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().creating_folder);

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().creating_folder);
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            original_draft.as_str()
        );

        // 4. Open folder inline rename while in Edit & Branch mode: Esc closes folder rename only.
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-rename-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().renaming_folder_id.is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().renaming_folder_id, None);
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            original_draft.as_str()
        );

        // 5. Next Esc with no sidebar popup/inline edit active cancels Edit & Branch mode.
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert!(view.read(cx).composer_input().read(cx).value().is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn virtualized_sidebar_and_inspector_caches_avoid_rebuilds_during_streaming(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;

    let now = chrono::Utc::now();
    let mut convs = Vec::with_capacity(1_000);
    for i in 0..1_000usize {
        let updated_at = now - chrono::Duration::minutes(i as i64);
        convs.push(shale_core::ConversationSummary {
            id: shale_core::ConversationId::new(),
            title: format!("Imported thread #{i:04}"),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: updated_at,
            updated_at,
            message_count: 2,
            preview: None,
        });
    }
    state.conversations = convs;

    let conv = shale_core::Conversation::new("Streaming bench");
    let conv_id = conv.id;
    let mut tree = shale_core::ConversationTree::new(conv);
    let u1 = shale_core::Message::user(conv_id, None, "Explain virtualization");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");
    let a1 = shale_core::Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        shale_core::DEFAULT_MODEL_ID,
        "First draft",
        MessageStatus::Complete,
    );
    tree.insert_message(a1).expect("insert branch 1");
    let a2 = shale_core::Message::assistant(
        conv_id,
        Some(u1_id),
        ProviderKind::Anthropic,
        shale_core::DEFAULT_MODEL_ID,
        "",
        MessageStatus::Streaming,
    );
    let a2_id = a2.id;
    tree.insert_message(a2).expect("insert branch 2");
    state.active_tree = Some(tree);

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Virtualized sidebar renders visible top rows without materializing off-screen rows.
        assert!(
            window.try_find("sidebar-thread-0").is_some(),
            "top visible sidebar thread must be rendered"
        );
        assert!(
            window.try_find("sidebar-thread-950").is_none(),
            "far off-screen sidebar thread must be virtualized away"
        );

        let sidebar_rebuilds_before = view.read(cx).state().sidebar_cache_rebuilds();
        let branch_rebuilds_before = view.read(cx).state().branch_map_cache_rebuilds();
        let path_rebuilds_before = view.read(cx).state().active_path_cache_rebuilds();
        assert!(sidebar_rebuilds_before >= 1);
        assert!(branch_rebuilds_before >= 1);

        // Stream 40 tokens and render a frame for each token: none of the caches may rebuild.
        for i in 0..40 {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamDelta {
                        conversation_id: conv_id,
                        message_id: a2_id,
                        text_delta: format!("token-{i} "),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        }

        assert_eq!(
            view.read(cx).state().sidebar_cache_rebuilds(),
            sidebar_rebuilds_before,
            "sidebar grouping cache must not rebuild on StreamDelta frames"
        );
        assert_eq!(
            view.read(cx).state().branch_map_cache_rebuilds(),
            branch_rebuilds_before,
            "inspector branch-map cache must not rebuild on StreamDelta frames"
        );
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            path_rebuilds_before,
            "active-path cache must not rebuild on StreamDelta frames"
        );

        // StreamFinished refreshes inspector usage & branch map without rebuilding sidebar.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: a2_id,
                    usage: Some(shale_core::TokenUsage {
                        input_tokens: 2_000,
                        output_tokens: 500,
                        cached_tokens: 0,
                        reasoning_tokens: 0,
                        ..shale_core::TokenUsage::default()
                    }),
                    latency: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).state().sidebar_cache_rebuilds(),
            sidebar_rebuilds_before,
            "StreamFinished should not rebuild sidebar grouping"
        );
        assert_eq!(
            view.read(cx).state().branch_map_cache_rebuilds(),
            branch_rebuilds_before + 1,
            "StreamFinished should refresh inspector branch map once"
        );
        let cost_label = window
            .find("inspector-session-cost")
            .label()
            .expect("inspector session cost label")
            .to_string();
        assert_ne!(
            cost_label, "Session cost $0.00",
            "inspector session cost must reflect finished usage"
        );

        // Filtering via sidebar search invalidates sidebar cache and surfaces thread #0950 at row 0.
        let search_input = view.read(cx).sidebar_search_input().clone();
        search_input.update(cx, |input, cx| {
            input.set_value("#0950", window, cx);
        });
        window.render_frame(cx);

        assert!(
            view.read(cx).state().sidebar_cache_rebuilds() > sidebar_rebuilds_before,
            "filtering sidebar must rebuild cached grouped rows"
        );
        assert_eq!(
            window.find("sidebar-thread-0").label(),
            Some("Imported thread #0950")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_preserves_scroll_position_across_updates_and_keyboard_reveal(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let now = chrono::Utc::now();

    let folder = shale_core::Folder {
        id: shale_core::FolderId::new(),
        name: "Projects".into(),
        sort_order: 0,
    };
    let folder_id = folder.id;
    state.folders = vec![folder];

    let mut convs = Vec::with_capacity(200);
    for i in 0..200usize {
        let updated_at = now - chrono::Duration::minutes(i as i64);
        convs.push(shale_core::ConversationSummary {
            id: shale_core::ConversationId::new(),
            title: format!("Scroll thread #{i:03}"),
            folder_id: if i < 5 { Some(folder_id) } else { None },
            pinned: false,
            preset_id: None,
            created_at: updated_at,
            updated_at,
            message_count: 1,
            preview: None,
        });
    }
    let active_summary = convs[10].clone();
    let rename_target = convs[80].clone();
    state.conversations = convs;

    let mut active_conv = shale_core::Conversation::new(&active_summary.title);
    active_conv.id = active_summary.id;
    let mut tree = shale_core::ConversationTree::new(active_conv);
    let u1 = shale_core::Message::user(active_summary.id, None, "Initial prompt");
    let u1_id = u1.id;
    tree.insert_message(u1).expect("insert user");
    state.active_tree = Some(tree);

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Scroll down to row 80 and verify the scroll offset sticks after render.
        view.read(cx)
            .sidebar_list_state()
            .scroll_to(gpui_kit::ListOffset {
                item_ix: 80,
                offset_in_item: gpui_kit::px(0.),
            });
        window.render_frame(cx);
        let scrolled_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert!(
            scrolled_ix >= 70,
            "sidebar should stay scrolled near row 80, got {scrolled_ix}"
        );

        // 2. MessageAdded bumps sidebar_generation and rebuilds cache: scroll must not reset to 0.
        let rebuilds_before_msg = view.read(cx).state().sidebar_cache_rebuilds();
        let reply = shale_core::Message::assistant(
            active_summary.id,
            Some(u1_id),
            ProviderKind::Anthropic,
            shale_core::DEFAULT_MODEL_ID,
            "New assistant reply",
            MessageStatus::Complete,
        );
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageAdded {
                    conversation_id: active_summary.id,
                    message: Box::new(reply),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx).state().sidebar_cache_rebuilds() > rebuilds_before_msg,
            "MessageAdded should rebuild sidebar cache"
        );
        let after_msg_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert_eq!(
            after_msg_ix, scrolled_ix,
            "MessageAdded must not reset sidebar scroll position to row 0"
        );

        // 3. ConversationSummaryUpdated (e.g. rename) rebuilds cache: scroll must not reset to 0.
        let rebuilds_before_summary = view.read(cx).state().sidebar_cache_rebuilds();
        let mut renamed = rename_target.clone();
        renamed.title = "Scroll thread #080 (renamed)".into();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated { summary: renamed },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            view.read(cx).state().sidebar_cache_rebuilds() > rebuilds_before_summary,
            "ConversationSummaryUpdated should rebuild sidebar cache"
        );
        let after_summary_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert_eq!(
            after_summary_ix, scrolled_ix,
            "ConversationSummaryUpdated must not reset sidebar scroll position to row 0"
        );

        // 4. Toggling inline rename mode remeasures without snapping to row 0.
        view.update(cx, |v, cx| {
            v.state.renaming_conversation_id = Some(rename_target.id);
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .sidebar_list_state()
                .logical_scroll_top()
                .item_ix,
            scrolled_ix,
            "starting inline rename must not reset sidebar scroll position"
        );
        view.update(cx, |v, cx| {
            v.state.renaming_conversation_id = None;
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .sidebar_list_state()
                .logical_scroll_top()
                .item_ix,
            scrolled_ix,
            "finishing inline rename must not reset sidebar scroll position"
        );

        // 5. Collapsing a folder changes row_count without changing search_query: scroll stays put.
        view.update(cx, |v, cx| {
            v.state.collapsed_folders.insert(folder_id);
            v.state.bump_sidebar_generation();
            cx.notify();
        });
        window.render_frame(cx);
        let after_collapse_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert!(
            after_collapse_ix >= 70,
            "collapsing a folder must preserve scroll position instead of resetting to 0, got {after_collapse_ix}"
        );

        // 6. Keyboard navigation after a sidebar_generation bump (before render) must keep
        //    scroll_to_reveal_item's scroll offset across the subsequent render_sidebar.
        view.update(cx, |v, cx| {
            v.state.sidebar_focused_index = Some(130);
            let mut bumped = rename_target.clone();
            bumped.title = "Scroll thread #080 (bumped before arrow)".into();
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated { summary: bumped },
                window,
                cx,
            );
        });
        // Press Down BEFORE rendering so SidebarCache rebuilds lazily inside move_sidebar_focus.
        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focused_index, Some(131));
        let after_key_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert!(
            after_key_ix > after_collapse_ix,
            "keyboard navigation must advance scroll past {after_collapse_ix} and not be wiped to 0 on the next render, got {after_key_ix}"
        );
        assert!(
            window.try_find("sidebar-thread-131").is_some(),
            "keyboard navigation must keep the focused row visible after render"
        );

        // 7. Changing the sidebar search filter resets scroll cleanly to row 0.
        let search_input = view.read(cx).sidebar_search_input().clone();
        search_input.update(cx, |input, cx| {
            input.set_value("#080", window, cx);
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .sidebar_list_state()
                .logical_scroll_top()
                .item_ix,
            0,
            "changing sidebar search filter should reset scroll to row 0"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_monthly_budget_update_immediately_updates_sidebar_spend_bar_and_guardrail(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.monthly_cost_summary.total_cost_usd = 10.0;
    state.monthly_budget_usd = 25.0;
    state.budget_warning_pct = 80.0;

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Initially $10 / $25 = 40% -> ok.
        let initial_meter = window
            .find("sidebar-cost-meter")
            .label()
            .expect("sidebar spend meter visible")
            .to_owned();
        assert!(
            initial_meter.contains("40%") && initial_meter.contains("ok"),
            "expected 40% ok sidebar spend meter, got: {initial_meter}"
        );

        // Open Settings -> Usage & Cost and lower budget to $12.00 ($10/$12 = 83% -> warning).
        view.update(cx, |v, cx| {
            v.state.settings_tab = shale_ui::SettingsTab::UsageCost;
            v.set_mode(shale_ui::AppMode::Settings, window, cx);
        });
        window.render_frame(cx);

        let budget_input = view.read(cx).monthly_budget_input().clone();
        budget_input.update(cx, |s, cx| s.set_value("12.00", window, cx));
        window.render_frame(cx);
        window.click("cost-monthly-budget-save", cx);
        window.render_frame(cx);

        let warn_meter = window
            .find("sidebar-cost-meter")
            .label()
            .expect("sidebar spend meter visible after budget save")
            .to_owned();
        assert!(
            warn_meter.contains("83%") && warn_meter.contains("warning"),
            "expected 83% warning sidebar spend meter, got: {warn_meter}"
        );

        // Lower budget further to $8.00 ($10/$8 = 125% -> over-budget).
        budget_input.update(cx, |s, cx| s.set_value("8.00", window, cx));
        window.render_frame(cx);
        window.click("cost-monthly-budget-save", cx);
        window.render_frame(cx);

        let over_meter = window
            .find("sidebar-cost-meter")
            .label()
            .expect("sidebar spend meter visible when over budget")
            .to_owned();
        assert!(
            over_meter.contains("125%") && over_meter.contains("over-budget"),
            "expected 125% over-budget sidebar spend meter, got: {over_meter}"
        );
    })
    .unwrap();

    let emitted = commands.lock().unwrap();
    assert!(
        emitted.iter().any(|cmd| matches!(
            cmd,
            AppCommand::UpdateMonthlyBudget { monthly_budget_usd, .. }
                if (*monthly_budget_usd - 8.0).abs() < 1e-6
        )),
        "saving monthly budget must emit AppCommand::UpdateMonthlyBudget"
    );
}

#[gpui_kit::test]
fn sidebar_search_without_matches_shows_empty_state_and_clear_restores_list(
    cx: &mut TestAppContext,
) {
    // The showcase state has folders, whose rows stay listed while filtering, so this also
    // covers the case where the list is not literally empty.
    let state = demo_showcase_state();
    assert!(!state.folders.is_empty());
    let folder_id = state.folders[0].id;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-no-matches").is_none());
        assert!(window.try_find("sidebar-empty-state").is_none());
        let all_visible = view.read(cx).state().visible_sidebar_conversation_ids();

        let search_input = view.read(cx).sidebar_search_input().clone();
        search_input.update(cx, |input, cx| input.set_value("zzqx", window, cx));
        window.render_frame(cx);
        let label = window
            .find("sidebar-no-matches")
            .label()
            .expect("no-match state is labeled")
            .to_owned();
        assert!(
            label.contains("No conversations match \u{201c}zzqx\u{201d}"),
            "{label}"
        );
        assert!(label.contains("Search conversations"), "{label}");
        assert!(window.try_find("sidebar-empty-state").is_none());

        // A very long query is clamped, so it cannot push the Clear action out of reach.
        search_input.update(cx, |input, cx| {
            input.set_value("zzqx ".repeat(200), window, cx);
        });
        window.render_frame(cx);
        let height = window.find("sidebar-no-matches").bounds().size.height;
        assert!(height < px(240.), "unclamped empty state: {height:?}");

        window.click("sidebar-clear-search", cx);
        window.render_frame(cx);
        assert_eq!(search_input.read(cx).value().as_ref(), "");
        assert!(search_input.read(cx).focus_handle(cx).is_focused(window));
        assert!(window.try_find("sidebar-no-matches").is_none());
        assert_eq!(
            view.read(cx).state().visible_sidebar_conversation_ids(),
            all_visible
        );

        // A match inside a collapsed folder has no row, but the folder shows its count, so
        // claiming that nothing matches would be wrong.
        view.update(cx, |view, _| {
            let state = view.state_mut();
            state.conversations[0].title = "zzqx in a folder".into();
            state.conversations[0].pinned = false;
            state.conversations[0].folder_id = Some(folder_id);
            state.collapsed_folders.insert(folder_id);
            state.bump_sidebar_generation();
        });
        search_input.update(cx, |input, cx| input.set_value("zzqx", window, cx));
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .visible_sidebar_conversation_ids()
                .is_empty()
        );
        assert!(window.try_find("sidebar-no-matches").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_shows_first_run_hint_only_after_an_empty_profile_has_loaded(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        // Before the engine reports the stored conversations the profile is not known to be empty.
        window.render_frame(cx);
        assert!(window.try_find("sidebar-empty-state").is_none());

        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::ConversationsLoaded {
                    conversations: Vec::new(),
                    folders: Vec::new(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let label = window
            .find("sidebar-empty-state")
            .label()
            .expect("first-run hint is labeled")
            .to_owned();
        assert!(label.contains("No conversations yet"), "{label}");
        assert!(window.try_find("sidebar-clear-search").is_none());

        let conversation = Conversation::new("First chat");
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: shale_core::ConversationSummary {
                        id: conversation.id,
                        title: conversation.title,
                        folder_id: None,
                        pinned: false,
                        preset_id: None,
                        created_at: conversation.created_at,
                        updated_at: conversation.updated_at,
                        message_count: 0,
                        preview: None,
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("sidebar-empty-state").is_none());
        assert!(window.try_find("sidebar-thread-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_empty_state_does_not_rewrap_while_the_sidebar_animates_open(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.conversations_loaded = true;
    state.sidebar_collapsed = true;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("toggle-sidebar", cx);
        window.render_frame(cx);
        let animating_width = window.find("shale-sidebar").bounds().size.width;
        assert!(
            animating_width < px(shale_ui::motion::SIDEBAR_EXPANDED_WIDTH / 2.),
            "sidebar must still be opening: {animating_width:?}"
        );
        let animating = window.find("sidebar-empty-state").bounds().size;

        // Reduced motion snaps the sidebar to its resting width.
        view.update(cx, |view, cx| view.set_reduced_motion(true, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("shale-sidebar").bounds().size.width,
            px(shale_ui::motion::SIDEBAR_EXPANDED_WIDTH)
        );
        let resting = window.find("sidebar-empty-state").bounds().size;
        assert_eq!(animating, resting);
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_font_scale_100_to_140_scales_titles_timestamps_headers_folders_and_rows_without_clipping(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let cb: CommandCallback = Arc::new(|_| {});
    let mut state = demo_showcase_state();
    state.monthly_cost_summary.total_cost_usd = 12.48;
    state.monthly_budget_usd = 50.0;

    let mut content = None;
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    #[derive(Clone, Copy, Debug)]
    struct SidebarBoundsSnapshot {
        new_chat_h: f32,
        new_chat_label_h: f32,
        folders_header_h: f32,
        folders_label_h: f32,
        folder_row_h: f32,
        folder_name_h: f32,
        folder_count_h: f32,
        section_header_h: f32,
        thread_row_h: f32,
        thread_title_h: f32,
        thread_time_h: f32,
        footer_h: f32,
        cost_label_h: f32,
        cost_value_h: f32,
    }

    let assert_contained = |child: gpui_kit::Bounds<gpui_kit::Pixels>,
                            parent: gpui_kit::Bounds<gpui_kit::Pixels>,
                            name: &str| {
        let ct: f32 = child.top().into();
        let cb: f32 = child.bottom().into();
        let cl: f32 = child.left().into();
        let cr: f32 = child.right().into();
        let pt: f32 = parent.top().into();
        let pb: f32 = parent.bottom().into();
        let pl: f32 = parent.left().into();
        let pr: f32 = parent.right().into();
        assert!(
            ct >= pt - 0.5 && cb <= pb + 0.5,
            "{name} clipped vertically: child=[{ct:.1}..{cb:.1}] vs parent=[{pt:.1}..{pb:.1}]"
        );
        assert!(
            cl >= pl - 0.5 && cr <= pr + 0.5,
            "{name} overflowed horizontally: child=[{cl:.1}..{cr:.1}] vs parent=[{pl:.1}..{pr:.1}]"
        );
    };

    let capture_and_verify = |window: &mut gpui_kit::Window,
                              expected_metrics: shale_ui::SidebarMetrics|
     -> SidebarBoundsSnapshot {
        let sidebar_bounds = window.find("shale-sidebar").bounds();
        let new_chat = window.find("sidebar-new-chat").bounds();
        let new_chat_label = window.find("sidebar-new-chat-label").bounds();
        let folders_header = window.find("sidebar-folders-header").bounds();
        let folders_label = window.find("sidebar-folders-header-label").bounds();
        let folder_row = window.find("sidebar-folder-0").bounds();
        let folder_name = window.find("sidebar-folder-name-0").bounds();
        let folder_count = window.find("sidebar-folder-count-0").bounds();

        // Find the first visible SectionHeader (e.g. PINNED or TODAY).
        let section_header = (0..12)
            .find_map(|ix| window.try_find(format!("sidebar-section-header-{ix}")))
            .expect("at least one sidebar section header must be visible")
            .bounds();

        let thread0 = window.find("sidebar-thread-0").bounds();
        let thread0_title = window.find("sidebar-thread-title-0").bounds();
        let thread1 = window.find("sidebar-thread-1").bounds();
        let thread1_title = window.find("sidebar-thread-title-1").bounds();
        let thread1_time = window.find("sidebar-thread-time-1").bounds();

        let footer = window.find("sidebar-footer").bounds();
        let cost_meter = window.find("sidebar-cost-meter").bounds();
        let cost_label = window.find("sidebar-cost-label").bounds();
        let cost_value = window.find("sidebar-cost-value").bounds();
        let settings_btn = window.find("sidebar-settings").bounds();

        // Every label stays strictly inside its container without vertical or horizontal clipping.
        assert_contained(new_chat_label, new_chat, "sidebar-new-chat-label");
        assert_contained(
            folders_label,
            folders_header,
            "sidebar-folders-header-label",
        );
        assert_contained(folder_name, folder_row, "sidebar-folder-name-0");
        assert_contained(folder_count, folder_row, "sidebar-folder-count-0");
        assert_contained(thread0_title, thread0, "sidebar-thread-title-0");
        assert_contained(thread1_title, thread1, "sidebar-thread-title-1");
        assert_contained(thread1_time, thread1, "sidebar-thread-time-1");
        assert_contained(cost_label, cost_meter, "sidebar-cost-label");
        assert_contained(cost_value, cost_meter, "sidebar-cost-value");
        assert_contained(cost_meter, footer, "sidebar-cost-meter");
        assert_contained(footer, sidebar_bounds, "sidebar-footer");
        assert!(
            f32::from(footer.bottom()) <= 600.5,
            "sidebar footer must stay within 900x600 viewport, bottom={}",
            f32::from(footer.bottom())
        );

        // Zero horizontal overlap inside folder, thread, and footer rows.
        assert!(
            f32::from(folder_name.right()) <= f32::from(folder_count.left()) + 0.5,
            "folder name overlaps item count: {} > {}",
            f32::from(folder_name.right()),
            f32::from(folder_count.left())
        );
        assert!(
            f32::from(thread1_title.right()) <= f32::from(thread1_time.left()) + 0.5,
            "thread title overlaps timestamp: {} > {}",
            f32::from(thread1_title.right()),
            f32::from(thread1_time.left())
        );
        assert!(
            f32::from(cost_label.right()) <= f32::from(cost_value.left()) + 0.5,
            "spend label overlaps spend value: {} > {}",
            f32::from(cost_label.right()),
            f32::from(cost_value.left())
        );
        assert!(
            f32::from(cost_meter.right()) <= f32::from(settings_btn.left()) + 0.5,
            "spend meter overlaps settings button: {} > {}",
            f32::from(cost_meter.right()),
            f32::from(settings_btn.left())
        );

        // Consecutive virtualized ListState rows never overlap vertically after remeasure.
        assert!(
            f32::from(folder_row.top()) >= f32::from(folders_header.bottom()) - 0.5,
            "folder row overlaps folders header: top={} < bottom={}",
            f32::from(folder_row.top()),
            f32::from(folders_header.bottom())
        );
        assert!(
            f32::from(thread1.top()) >= f32::from(thread0.bottom()) - 0.5,
            "consecutive thread rows overlap vertically: thread1.top={} < thread0.bottom={}",
            f32::from(thread1.top()),
            f32::from(thread0.bottom())
        );

        // Row heights match the computed scaled SidebarMetrics.
        assert!(
            (f32::from(new_chat.size.height) - expected_metrics.row_height_px).abs() <= 1.0,
            "new-chat height {} != expected {}",
            f32::from(new_chat.size.height),
            expected_metrics.row_height_px
        );
        assert!(
            (f32::from(folder_row.size.height) - expected_metrics.folder_height_px).abs() <= 1.0,
            "folder row height {} != expected {}",
            f32::from(folder_row.size.height),
            expected_metrics.folder_height_px
        );
        assert!(
            (f32::from(thread0.size.height) - expected_metrics.row_height_px).abs() <= 1.0,
            "thread row height {} != expected {}",
            f32::from(thread0.size.height),
            expected_metrics.row_height_px
        );
        assert!(
            (f32::from(thread1.size.height) - expected_metrics.row_height_px).abs() <= 1.0,
            "thread 1 row height {} != expected {}",
            f32::from(thread1.size.height),
            expected_metrics.row_height_px
        );

        SidebarBoundsSnapshot {
            new_chat_h: new_chat.size.height.into(),
            new_chat_label_h: new_chat_label.size.height.into(),
            folders_header_h: folders_header.size.height.into(),
            folders_label_h: folders_label.size.height.into(),
            folder_row_h: folder_row.size.height.into(),
            folder_name_h: folder_name.size.height.into(),
            folder_count_h: folder_count.size.height.into(),
            section_header_h: section_header.size.height.into(),
            thread_row_h: thread1.size.height.into(),
            thread_title_h: thread1_title.size.height.into(),
            thread_time_h: thread1_time.size.height.into(),
            footer_h: footer.size.height.into(),
            cost_label_h: cost_label.size.height.into(),
            cost_value_h: cost_value.size.height.into(),
        }
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let snap_100 = capture_and_verify(window, shale_ui::SidebarMetrics::new(false, 1.0));

        // Scale to 120% live via ZoomIn shortcut (4 x +5%) while the sidebar is open at 900x600.
        for _ in 0..4 {
            window.press(&mod_shortcut("="), cx);
        }
        window.render_frame(cx);
        assert!((view.read(cx).state().ui_font_scale - 1.20).abs() < 1e-4);
        let snap_120 = capture_and_verify(window, shale_ui::SidebarMetrics::new(false, 1.20));

        // Scale to 140% (+4 x +5%).
        for _ in 0..4 {
            window.press(&mod_shortcut("="), cx);
        }
        window.render_frame(cx);
        assert!((view.read(cx).state().ui_font_scale - 1.40).abs() < 1e-4);
        let snap_140 = capture_and_verify(window, shale_ui::SidebarMetrics::new(false, 1.40));

        // Every sidebar text element and container must scale strictly upward 100% -> 120% -> 140%.
        assert!(
            snap_100.new_chat_h < snap_120.new_chat_h && snap_120.new_chat_h < snap_140.new_chat_h
        );
        assert!(
            snap_100.new_chat_label_h < snap_120.new_chat_label_h
                && snap_120.new_chat_label_h < snap_140.new_chat_label_h
        );
        assert!(
            snap_100.folders_header_h < snap_120.folders_header_h
                && snap_120.folders_header_h < snap_140.folders_header_h
        );
        assert!(
            snap_100.folders_label_h < snap_120.folders_label_h
                && snap_120.folders_label_h < snap_140.folders_label_h
        );
        assert!(
            snap_100.folder_row_h < snap_120.folder_row_h
                && snap_120.folder_row_h < snap_140.folder_row_h
        );
        assert!(
            snap_100.folder_name_h < snap_120.folder_name_h
                && snap_120.folder_name_h < snap_140.folder_name_h
        );
        assert!(
            snap_100.folder_count_h < snap_120.folder_count_h
                && snap_120.folder_count_h < snap_140.folder_count_h
        );
        assert!(
            snap_100.section_header_h < snap_120.section_header_h
                && snap_120.section_header_h < snap_140.section_header_h
        );
        assert!(
            snap_100.thread_row_h < snap_120.thread_row_h
                && snap_120.thread_row_h < snap_140.thread_row_h
        );
        assert!(
            snap_100.thread_title_h < snap_120.thread_title_h
                && snap_120.thread_title_h < snap_140.thread_title_h
        );
        assert!(
            snap_100.thread_time_h < snap_120.thread_time_h
                && snap_120.thread_time_h < snap_140.thread_time_h
        );
        assert!(snap_100.footer_h < snap_120.footer_h && snap_120.footer_h < snap_140.footer_h);
        assert!(
            snap_100.cost_label_h < snap_120.cost_label_h
                && snap_120.cost_label_h < snap_140.cost_label_h
        );
        assert!(
            snap_100.cost_value_h < snap_120.cost_value_h
                && snap_120.cost_value_h < snap_140.cost_value_h
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_font_scale_140_compact_density_and_scroll_preservation(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.compact_density = true;
    let now = chrono::Utc::now();
    for i in 0..80usize {
        let ts = now - chrono::Duration::minutes((i + 30) as i64);
        state.conversations.push(shale_core::ConversationSummary {
            id: shale_core::ConversationId::new(),
            title: format!("Compact scale thread #{i:02}"),
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: ts,
            updated_at: ts,
            message_count: 2,
            preview: None,
        });
    }

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let row_h_100: f32 = window.find("sidebar-thread-1").bounds().size.height.into();
        let title_h_100: f32 = window
            .find("sidebar-thread-title-1")
            .bounds()
            .size
            .height
            .into();
        let time_h_100: f32 = window
            .find("sidebar-thread-time-1")
            .bounds()
            .size
            .height
            .into();
        assert!((row_h_100 - 24.0).abs() <= 1.0);

        // Increase font scale to 140% while in compact density: rows must grow to clear text.
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.40, cx);
        });
        window.render_frame(cx);

        let expected = shale_ui::SidebarMetrics::new(true, 1.40);
        let thread0 = window.find("sidebar-thread-0").bounds();
        let thread1 = window.find("sidebar-thread-1").bounds();
        let title1 = window.find("sidebar-thread-title-1").bounds();
        let time1 = window.find("sidebar-thread-time-1").bounds();

        assert!(
            (f32::from(thread1.size.height) - expected.row_height_px).abs() <= 1.0,
            "compact 140% thread height {} != expected {}",
            f32::from(thread1.size.height),
            expected.row_height_px
        );
        assert!(f32::from(title1.size.height) > title_h_100);
        assert!(f32::from(time1.size.height) > time_h_100);
        assert!(
            f32::from(title1.top()) >= f32::from(thread1.top()) - 0.5
                && f32::from(title1.bottom()) <= f32::from(thread1.bottom()) + 0.5,
            "compact 140% title clipped inside row"
        );
        assert!(
            f32::from(time1.top()) >= f32::from(thread1.top()) - 0.5
                && f32::from(time1.bottom()) <= f32::from(thread1.bottom()) + 0.5,
            "compact 140% timestamp clipped inside row"
        );
        assert!(
            f32::from(thread1.top()) >= f32::from(thread0.bottom()) - 0.5,
            "compact 140% consecutive thread rows overlap vertically"
        );

        // Scroll down and reset zoom via Cmd/Ctrl+0: remeasures rows without resetting scroll to 0.
        view.read(cx)
            .sidebar_list_state()
            .scroll_to(gpui_kit::ListOffset {
                item_ix: 40,
                offset_in_item: gpui_kit::px(0.),
            });
        window.render_frame(cx);
        let scrolled_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert!(scrolled_ix >= 30);

        window.press(&mod_shortcut("0"), cx);
        window.render_frame(cx);
        assert!((view.read(cx).state().ui_font_scale - 1.0).abs() < 1e-4);
        let after_reset_ix = view
            .read(cx)
            .sidebar_list_state()
            .logical_scroll_top()
            .item_ix;
        assert!(
            after_reset_ix >= 25,
            "zoom reset must remeasure in place rather than snapping scroll to 0, got {after_reset_ix}"
        );
    })
    .unwrap();
}
