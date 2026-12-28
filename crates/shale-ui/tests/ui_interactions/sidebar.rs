use super::helpers::*;
use super::*;
use shale_ui::SidebarFocusTarget;

fn thread(id: shale_core::ConversationId) -> Option<SidebarFocusTarget> {
    Some(SidebarFocusTarget::Conversation(id))
}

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

        // The composer has focus at launch. F6 moves on to the sidebar list.
        window.press("f6", cx);

        // Starts from the open thread, the first of the two pinned ones. The folder comes next.
        let folder_id = view.read(cx).state().folders[0].id;
        window.press("down", cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(visible[1]));
        window.press("down", cx);
        assert_eq!(
            view.read(cx).state().sidebar_focus,
            Some(SidebarFocusTarget::Folder(folder_id))
        );

        window.press("up", cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(visible[1]));

        // Press Enter -> emits SelectConversation for that exact thread
        let target_id = visible[1];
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
fn sidebar_click_focuses_composer_and_f6_returns_to_list_and_filter(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let visible = view.read(cx).state().visible_sidebar_conversation_ids();

        // Clicking a sidebar row selects it and moves focus to the composer (#716).
        window.click("sidebar-thread-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(visible[0]));

        let composer = view.read(cx).composer_input().clone();
        assert!(composer.read(cx).focus_handle(cx).is_focused(window));

        // F6 returns to the list, where arrow navigation continues from the clicked row.
        window.press("f6", cx);
        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(visible[1]));

        commands.lock().unwrap().clear();
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == visible[1]
        )));

        // Opening a chat with Enter focuses the composer as well.
        assert!(composer.read(cx).focus_handle(cx).is_focused(window));
        window.press("f6", cx);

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

        let first = thread(view.read(cx).state().visible_sidebar_conversation_ids()[0]);

        // Anchor sidebar_focus on the first thread.
        window.click("sidebar-thread-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focus, first);

        // 1. New-folder inline input must keep focus and not move sidebar_focus on Up/Down.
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
        assert_eq!(view.read(cx).state().sidebar_focus, first);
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
        assert_eq!(view.read(cx).state().sidebar_focus, first);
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
        assert_eq!(view.read(cx).state().sidebar_focus, first);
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
            archived: false,
            tags: Vec::new(),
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
                    pricing: None,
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

    let folder = shale_core::Folder::new("Projects", 0);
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
            archived: false,
            tags: Vec::new(),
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

        // Arrow keys belong to the composer until the list has focus.
        window.press("f6", cx);

        // 6. Keyboard navigation after a sidebar_generation bump (before render) must keep
        //    scroll_to_reveal_item's scroll offset across the subsequent render_sidebar.
        view.update(cx, |v, cx| {
            let visible = v.state.visible_sidebar_conversation_ids();
            v.state
                .focus_sidebar_row(SidebarFocusTarget::Conversation(visible[130]));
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
        let expected = thread(view.read(cx).state().visible_sidebar_conversation_ids()[131]);
        assert_eq!(view.read(cx).state().sidebar_focus, expected);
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
            label.contains("No chats match \u{201c}zzqx\u{201d}"),
            "{label}"
        );
        assert!(label.contains("Search chats"), "{label}");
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

        // A match inside a collapsed folder is listed like any other.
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
        assert_eq!(
            window.find("sidebar-thread-0").label(),
            Some("zzqx in a folder, Reply running")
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
        assert!(label.contains("No chats yet"), "{label}");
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
                        archived: false,
                        tags: Vec::new(),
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
fn folder_settings_and_new_chat_in_folder(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let folder_id = state.folders[0].id;
    let preset_id = state.presets[0].id;
    let mut chat = shale_core::Conversation::new("chat");
    chat.folder_id = Some(folder_id);
    state.active_tree = Some(shale_core::ConversationTree::new(chat.clone()));
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("composer-folder-setup").is_none());

        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-settings-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-folder-editor").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-folder-editor").is_none());

        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-settings-0", cx);
        window.render_frame(cx);
        window.click("folder-editor-preset-1", cx);
        let input = view.read(cx).folder_instructions_input().clone();
        input.update(cx, |s, cx| s.set_value("Be formal.", window, cx));
        window.render_frame(cx);
        // Escape must not throw the typed text away without asking.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("folder-editor-discard-question").is_some());
        window.click("folder-editor-keep-editing", cx);
        window.render_frame(cx);
        assert!(window.try_find("folder-editor-discard-question").is_none());
        assert_eq!(input.read(cx).value().as_ref(), "Be formal.");
        window.click("folder-editor-save", cx);
        window.render_frame(cx);
        // The dialog keeps the text until the engine has saved it.
        let window_id = view.read(cx).state().window_id;
        let finish =
            |request_id, outcome, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
                view.update(cx, |v, cx| {
                    let event = CoreEvent::FolderSaveFinished {
                        window_id,
                        request_id,
                        outcome,
                    };
                    v.apply_core_event(event, window, cx);
                });
                window.render_frame(cx);
            };
        finish(1, FolderSaveOutcome::Failed, window, cx);
        assert!(window.try_find("shale-folder-editor").is_some());
        assert_eq!(input.read(cx).value().as_ref(), "Be formal.");
        assert_eq!(view.read(cx).state().folders[0].instructions, None);

        window.click("folder-editor-save", cx);
        let current = FolderSettings::new(Some("Be brief."), None);
        let changed = FolderSaveOutcome::ChangedMeanwhile { current };
        finish(2, changed, window, cx);
        assert!(window.try_find("folder-editor-changed-elsewhere").is_some());
        assert_eq!(input.read(cx).value().as_ref(), "Be formal.");
        window.click("folder-editor-save", cx);
        let mut folders = view.read(cx).state().folders.clone();
        folders[0].instructions = Some("Be formal.".into());
        folders[0].default_preset_id = Some(preset_id);
        let conversations = view.read(cx).state().conversations.clone();
        view.update(cx, |v, cx| {
            let event = CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            };
            v.apply_core_event(event, window, cx);
        });
        finish(3, FolderSaveOutcome::Saved, window, cx);
        assert!(window.try_find("shale-folder-editor").is_none());

        // The open chat was in the folder before, so it offers the new instructions.
        window.click("composer-folder-setup-action", cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-new-chat-0", cx);
        assert!(view.read(cx).state().active_tree.is_none());
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(c,
        AppCommand::SaveFolderSetup { request_id: 1, folder_id: id, loaded, settings, .. }
            if *id == folder_id
                && *loaded == FolderSettings::default()
                && *settings == FolderSettings::new(Some("Be formal."), Some(preset_id))
    )));
    // The second save replaces the version that the dialog has named.
    assert!(commands.iter().any(|c| matches!(c,
        AppCommand::SaveFolderSetup { request_id: 3, loaded, .. }
            if *loaded == FolderSettings::new(Some("Be brief."), None)
    )));
    assert!(commands.iter().any(|c| matches!(c,
        AppCommand::MoveConversationToFolder { conversation_id, folder_id: Some(id) }
            if *conversation_id == chat.id && *id == folder_id
    )));
    assert!(commands.iter().any(|c| matches!(c,
        AppCommand::CreateConversation { folder_id: Some(id), preset_id: None, .. }
            if *id == folder_id
    )));
}

#[gpui_kit::test]
fn removed_folder_preset_keeps_the_text_and_sends_nothing(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let mut folder = shale_core::Folder::new("Client X", 0);
    folder.default_preset_id = Some(shale_core::PresetId::new());
    state.folders = vec![folder.clone()];
    let mut chat = shale_core::Conversation::new("chat");
    chat.join_folder(Some(&folder));
    let picked = state.presets[0].id;
    state.active_tree = Some(shale_core::ConversationTree::new(chat.clone()));
    let (handle, view, commands) = mount_window(cx, state);
    let sent = |commands: &std::sync::Mutex<Vec<AppCommand>>| {
        let commands = commands.lock().unwrap();
        let is_send = |c: &&AppCommand| matches!(c, AppCommand::SendMessage { .. });
        commands.iter().filter(is_send).count()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("private question", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(sent(&commands), 0);
        assert_eq!(input.read(cx).value().as_ref(), "private question");
        let notice = view.read(cx).state().notifications.last().cloned().unwrap();
        assert!(notice.message.contains("was removed, so nothing was sent"));

        window.click("composer-folder-setup-action", cx);
        window.render_frame(cx);
        window.click("composer-folder-setup-preset-0", cx);
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert_eq!(sent(&commands), 1);
    })
    .unwrap();

    // The pick is saved on the chat and does not become the choice for other chats.
    let commands = commands.lock().unwrap();
    assert!(commands.iter().any(|c| matches!(c,
        AppCommand::SetConversationSelection { conversation_id, preset_id, .. }
            if *conversation_id == chat.id && *preset_id == Some(picked)
    )));
    let is_select = |c: &AppCommand| matches!(c, AppCommand::SelectPreset { .. });
    assert!(!commands.iter().any(is_select));
}

/// The invisible buttons of a folder row take no room from its name.
#[gpui_kit::test]
fn long_folder_name_uses_the_row_until_its_buttons_show(cx: &mut TestAppContext) {
    let name = "Quarterly planning and research";
    let mut state = demo_showcase_state();
    state.folders[0].name = name.into();
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let row = window.find("sidebar-folder-0").bounds();
        let shown = window.find(("sidebar-folder-name", 0usize)).bounds();
        assert!(shown.size.width > px(120.), "{shown:?}");

        let buttons = ["new-chat", "settings", "rename", "delete"]
            .map(|action| gpui_kit::SharedString::from(format!("sidebar-folder-{action}-0")));
        for button in &buttons {
            let bounds = window.find(button.clone()).bounds();
            assert!(row.contains(&bounds.center()));
            assert!(bounds.size.width >= px(24.) && bounds.size.height >= px(24.));
        }
        let [new_chat, settings, rename, delete] = buttons;
        window.hover("sidebar-folder-0", cx);
        window.click(new_chat, cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().active_conversation_id(),
            None,
            "clicked new"
        );
        window.hover("sidebar-folder-0", cx);
        window.click(settings, cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-folder-editor").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click(rename, cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().renaming_folder_id.is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click(delete, cx);
    })
    .unwrap();
    let commands = commands.lock().unwrap();
    let is_delete = |c: &AppCommand| matches!(c, AppCommand::DeleteFolder { .. });
    assert!(commands.iter().any(is_delete));
}

/// The folder dialog keeps the keyboard to itself. Only the global shortcut opens something above.
#[gpui_kit::test]
fn folder_dialog_keeps_focus_and_shortcuts_to_itself(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-settings-0", cx);
        window.render_frame(cx);
        // Tab writes a tab character while the text has the focus, so start at a button.
        let is_focused = |id: &'static str, window: &gpui_kit::Window| {
            window.try_find(id).and_then(|node| node.focused()) == Some(true)
        };
        window.press("shift-tab", cx);
        window.render_frame(cx);
        let mut visited = Vec::new();
        for _ in 0..40 {
            for id in ["folder-editor-cancel", "folder-editor-save"] {
                if is_focused(id, window) && !visited.contains(&id) {
                    visited.push(id);
                }
            }
            let behind = gpui_kit::base::test_support::snapshots(window)
                .iter()
                .filter(|node| node.focused() == Some(true))
                .filter_map(|node| node.path().last().map(|id| id.to_string()))
                .find(|id| id.starts_with("sidebar") || id.starts_with("titlebar"));
            assert_eq!(behind, None);
            window.press("shift-tab", cx);
            window.render_frame(cx);
        }
        assert_eq!(visited.len(), 2, "{visited:?}");

        window.press(&mod_shortcut("k"), cx);
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert!(!view.read(cx).state().keyboard_cheatsheet_open);

        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::QuickAskTriggered, window, cx);
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert!(window.try_find("shale-folder-editor").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-folder-editor").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn message_for_a_new_chat_stays_if_the_folder_preset_was_removed(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let mut folder = shale_core::Folder::new("Client X", 0);
    folder.default_preset_id = Some(shale_core::PresetId::new());
    state.folders = vec![folder];
    state.active_tree = None;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-new-chat-0", cx);
        let input = view.read(cx).composer_input().clone();
        input.update(cx, |s, cx| s.set_value("private question", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(input.read(cx).value().as_ref(), "private question");
        let notice = view.read(cx).state().notifications.last().cloned().unwrap();
        assert!(notice.message.contains("was removed, so nothing was sent"));
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    assert!(!commands.iter().any(|c| matches!(
        c,
        AppCommand::StartConversation { .. } | AppCommand::SendMessage { .. }
    )));
}

#[gpui_kit::test]
fn enter_opens_the_focused_thread_after_another_window_reorders_the_list(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        window.press("down", cx);
        let target = view.read(cx).state().visible_sidebar_conversation_ids()[1];
        assert_eq!(view.read(cx).state().sidebar_focus, thread(target));

        // Pinned by another window, so it takes the place of the focused row.
        let mut moved = view.read(cx).state().conversations[5].clone();
        moved.pinned = true;
        moved.updated_at = chrono::Utc::now();
        view.update(cx, |v, cx| {
            let event = CoreEvent::ConversationSummaryUpdated { summary: moved };
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        let visible = view.read(cx).state().visible_sidebar_conversation_ids();
        assert_eq!(visible[2], target);

        commands.lock().unwrap().clear();
        window.press("enter", cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == target
        )));

        window.press("f6", cx);

        // Once it is deleted, Enter must not open the row that took its place.
        view.update(cx, |v, cx| {
            let event = CoreEvent::ConversationDeleted {
                conversation_id: target,
            };
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.press("enter", cx);
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SelectConversation { .. }))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_keys_toggle_folders_rename_rows_and_open_the_action_tray(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        let folder_id = view.read(cx).state().folders[0].id;
        let target = view.read(cx).state().visible_sidebar_conversation_ids()[1];
        let is_collapsed =
            |cx: &gpui_kit::App| view.read(cx).state().collapsed_folders.contains(&folder_id);

        // Shift+F10 opens the tray of the focused thread, and Tab reaches its first button.
        window.press("down", cx);
        window.press("shift-f10", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, Some(target));
        window.press("tab", cx);
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::PinConversation { conversation_id, pinned: false }
                if *conversation_id == target
        )));

        // The button is gone, and the list has the focus again without a click.
        let before = view.read(cx).state().sidebar_focus;
        window.press("down", cx);
        assert_ne!(view.read(cx).state().sidebar_focus, before);

        // Folder: Left closes, Right opens, Enter toggles, F2 renames.
        view.update(cx, |v, cx| {
            v.sidebar_search_input().clone().update(cx, |input, cx| {
                input.focus(window, cx);
            });
            v.state
                .focus_sidebar_row(SidebarFocusTarget::Folder(folder_id));
        });
        window.render_frame(cx);
        window.press("left", cx);
        assert!(
            !is_collapsed(cx),
            "Left moves the caret in the search input"
        );
        window.press("escape", cx);
        window.render_frame(cx);
        window.press("left", cx);
        assert!(is_collapsed(cx));
        window.press("right", cx);
        assert!(!is_collapsed(cx));
        window.press("enter", cx);
        assert!(is_collapsed(cx));

        window.press("f2", cx);
        window.render_frame(cx);
        let rename_input = view.read(cx).rename_input().clone();
        assert_eq!(view.read(cx).state().renaming_folder_id, Some(folder_id));
        assert!(rename_input.read(cx).focus_handle(cx).is_focused(window));
        rename_input.update(cx, |input, cx| input.set_value("Renamed", window, cx));
        window.render_frame(cx);
        window.click("sidebar-folder-rename-confirm", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::RenameFolder { name, .. } if name == "Renamed"
        )));

        // The list has the focus again, so the arrow keys still work.
        window.press("right", cx);
        assert!(!is_collapsed(cx));
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_refreshes_once_at_local_midnight_without_other_wake_ups(cx: &mut TestAppContext) {
    use chrono::Timelike as _;
    use std::time::Duration;

    // Noon in the window's time zone, so midnight is twelve hours away at any time of day.
    let seconds_of_day = chrono::Utc::now().time().num_seconds_from_midnight() as i32;
    let mut state = shale_ui::ShaleUiState::default();
    state.timestamp_offset = chrono::FixedOffset::east_opt(12 * 3600 - seconds_of_day);
    let (_handle, view, _commands) = mount_window(cx, state);
    cx.run_until_parked();

    let refreshes = Arc::new(Mutex::new(0usize));
    let counter = refreshes.clone();
    let _subscription =
        cx.update(|cx| cx.observe(&view, move |_, _| *counter.lock().unwrap() += 1));

    cx.executor()
        .advance_clock(Duration::from_secs(12 * 3600 - 120));
    cx.run_until_parked();
    assert_eq!(
        *refreshes.lock().unwrap(),
        0,
        "nothing runs before midnight"
    );

    cx.executor().advance_clock(Duration::from_secs(240));
    cx.run_until_parked();
    assert_eq!(*refreshes.lock().unwrap(), 1);
}

#[gpui_kit::test]
fn superseded_selection_is_not_revived_by_another_windows_load(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.multi_window_scoped = true;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        let active_id = view.read(cx).state().active_conversation_id();
        let visible = view.read(cx).state().visible_sidebar_conversation_ids();
        let row = visible
            .iter()
            .position(|id| Some(*id) != active_id)
            .expect("an inactive thread");
        let target_id = visible[row];

        // Opening a thread with the keyboard awaits its load, exactly like a click.
        view.update(cx, |v, _| {
            v.state_mut()
                .focus_sidebar_row(SidebarFocusTarget::Conversation(target_id))
        });
        window.press("enter", cx);
        assert_eq!(
            view.read(cx).state().pending_conversation_id,
            Some(target_id)
        );

        // Forking from the same window supersedes that selection in the engine.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-fork", cx);
        assert_eq!(view.read(cx).state().pending_conversation_id, None);

        // Another window loading the same thread must not switch this window to it.
        let mut conversation = shale_core::Conversation::new("Loaded elsewhere");
        conversation.id = target_id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(shale_core::ConversationTree::new(conversation)),
                },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().active_conversation_id(), active_id);
    })
    .unwrap();
}

/// Presses the key and sends the repeats of a held key before the release.
fn hold(window: &mut gpui_kit::Window, key: &'static str, cx: &mut gpui_kit::App) {
    use gpui_kit::{InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke};

    let keystroke = Keystroke::parse(key).expect("key");
    for is_held in [false, true, true, true] {
        let event = KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held,
            prefer_character_input: false,
        };
        window.dispatch_event(event.to_platform_input(), cx);
        window.render_frame(cx);
    }
    window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
}

#[gpui_kit::test]
fn every_way_out_of_the_action_tray_gives_the_focus_back_to_the_list(cx: &mut TestAppContext) {
    // The first folder of the demo holds the thread, so all actions are offered.
    let mut state = demo_showcase_state();
    let folder_id = state.folders[0].id;
    let target = state
        .active_conversation_id()
        .expect("the demo has an open thread");
    for conversation in &mut state.conversations {
        if conversation.id == target {
            conversation.pinned = false;
            conversation.folder_id = Some(folder_id);
        }
    }
    state.bump_sidebar_generation();
    let actions = [
        "thread-action-pin",
        "thread-action-select",
        "thread-action-fork",
        "thread-action-new-window",
        "thread-action-move-folder-0",
        "thread-action-unfile",
        "sidebar-rename-cancel",
    ];

    for action in actions {
        let (handle, view, _) = mount_window(cx, state.clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, _| {
                v.state_mut()
                    .focus_sidebar_row(SidebarFocusTarget::Conversation(target))
            });
            window.press("f6", cx);
            window.press("shift-f10", cx);
            window.render_frame(cx);
            if action == "sidebar-rename-cancel" {
                window.click("thread-action-rename", cx);
                window.render_frame(cx);
            }
            window.click(action, cx);
            window.render_frame(cx);

            view.update(cx, |v, _| {
                v.state_mut()
                    .focus_sidebar_row(SidebarFocusTarget::Folder(folder_id))
            });
            window.press("down", cx);
            assert_ne!(
                view.read(cx).state().sidebar_focus,
                Some(SidebarFocusTarget::Folder(folder_id)),
                "arrow keys must work after {action}"
            );
            window.press(&mod_shortcut("k"), cx);
            assert!(
                view.read(cx).state().command_palette_open,
                "shortcuts must work after {action}"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn delete_key_asks_about_the_focused_thread_after_the_list_moved(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    let deletes = || {
        let commands = commands.lock().unwrap();
        commands
            .iter()
            .filter(|c| matches!(c, AppCommand::DeleteConversation { .. }))
            .count()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        window.press("down", cx);
        let target = view.read(cx).state().visible_sidebar_conversation_ids()[1];
        let mut moved = view.read(cx).state().conversations[5].clone();
        moved.pinned = true;
        moved.updated_at = chrono::Utc::now();
        view.update(cx, |v, cx| {
            let event = CoreEvent::ConversationSummaryUpdated { summary: moved };
            v.apply_core_event(event, window, cx);
        });

        // Holding the key asks once and never answers the question.
        for key in ["delete", "backspace"] {
            hold(window, key, cx);
            let pending = view
                .read(cx)
                .state()
                .pending_delete
                .clone()
                .expect("asks first");
            assert!(matches!(
                pending.target,
                shale_ui::DeleteTarget::Conversation { conversation_id, .. }
                    if conversation_id == target
            ));
            assert_eq!(deletes(), 0);

            // Cancel has the focus, and the list gets it back.
            window.press("enter", cx);
            window.render_frame(cx);
            assert!(view.read(cx).state().pending_delete.is_none());
            assert_eq!(deletes(), 0);
            assert_eq!(view.read(cx).state().sidebar_focus, thread(target));
        }

        // In the search field the key edits the text.
        view.update(cx, |v, cx| {
            v.sidebar_search_input()
                .clone()
                .update(cx, |input, cx| input.focus(window, cx));
        });
        window.render_frame(cx);
        window.press("backspace", cx);
        assert!(view.read(cx).state().pending_delete.is_none());

        // There is no question for folders, so the key does nothing there.
        window.press("escape", cx);
        window.render_frame(cx);
        let folder_id = view.read(cx).state().folders[0].id;
        view.update(cx, |v, _| {
            v.state_mut()
                .focus_sidebar_row(SidebarFocusTarget::Folder(folder_id))
        });
        commands.lock().unwrap().clear();
        window.press("delete", cx);
        assert!(view.read(cx).state().pending_delete.is_none());
        assert!(commands.lock().unwrap().is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn enter_shows_the_focused_thread_in_a_window_of_the_app(cx: &mut TestAppContext) {
    // Every window of the app has this flag, and ignores threads that it did not ask for.
    let mut state = demo_showcase_state();
    state.multi_window_scoped = true;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        window.press("down", cx);
        let target = view.read(cx).state().visible_sidebar_conversation_ids()[1];
        assert_eq!(view.read(cx).state().sidebar_focus, thread(target));
        assert_ne!(view.read(cx).state().active_conversation_id(), Some(target));

        commands.lock().unwrap().clear();
        window.press("enter", cx);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == target
        )));

        let mut conversation = shale_core::Conversation::new("Opened with Enter");
        conversation.id = target;
        view.update(cx, |v, cx| {
            let tree = Box::new(shale_core::ConversationTree::new(conversation));
            v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
        });
        assert_eq!(view.read(cx).state().active_conversation_id(), Some(target));
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_keys_keep_the_focused_row_in_view_without_a_jump(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let mut state = shale_ui::ShaleUiState::default();
    state.folders = (0..40)
        .map(|i| shale_core::Folder {
            default_preset_id: None,
            instructions: None,
            id: shale_core::FolderId::new(),
            name: format!("Folder {i:02}"),
            sort_order: i,
            parent_id: None,
        })
        .collect();
    let folder_id = state.folders[20].id;
    state.conversations = (0..100)
        .map(|i| shale_core::ConversationSummary {
            id: shale_core::ConversationId::new(),
            title: format!("Thread {i:03}"),
            folder_id: (i < 3).then_some(folder_id),
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now,
            updated_at: now - chrono::Duration::minutes(i),
            message_count: 1,
            preview: None,
        })
        .collect();
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let list = view.read(cx).sidebar_list_state().clone();
        let scroll_to = |item_ix: usize| {
            list.scroll_to(gpui_kit::ListOffset {
                item_ix,
                offset_in_item: px(7.),
            });
        };
        let scroll_top = || {
            let top = list.logical_scroll_top();
            // Rounded, because new row heights rescale the offset.
            (top.item_ix, f32::from(top.offset_in_item).round())
        };
        let is_collapsed =
            |cx: &gpui_kit::App| view.read(cx).state().collapsed_folders.contains(&folder_id);

        window.render_frame(cx);
        // The composer has the focus until F6 moves it to the list.
        window.press("f6", cx);
        view.update(cx, |v, _| {
            v.state_mut()
                .focus_sidebar_row(SidebarFocusTarget::Folder(folder_id));
        });
        scroll_to(12);
        window.render_frame(cx);
        assert!(window.try_find("sidebar-folder-20").is_some());

        // The folder is in full view, so the list stays where it is.
        let before = scroll_top();
        for (key, collapsed) in [("left", true), ("right", false)] {
            window.press(key, cx);
            window.render_frame(cx);
            assert_eq!(is_collapsed(cx), collapsed);
            assert_eq!(scroll_top(), before, "{key} must not scroll the list");
        }

        // A held Enter toggles once.
        hold(window, "enter", cx);
        assert!(is_collapsed(cx));

        // F2 on a row that was scrolled away brings it back, so that its input gets the keys.
        scroll_to(100);
        window.render_frame(cx);
        assert!(window.try_find("sidebar-folder-20").is_none());
        window.press("f2", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().renaming_folder_id, Some(folder_id));
        assert!(window.try_find("sidebar-folder-rename-confirm").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().renaming_folder_id, None);
        assert!(window.try_find("sidebar-folder-20").is_some());
    })
    .unwrap();
}

/// The delete icon has the focus after a click and disappears with its folder.
#[gpui_kit::test]
fn shortcuts_work_after_a_folder_is_deleted(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    // Another folder must remain, whose icon could wrongly take over the focus.
    let mut second = state.folders[0].clone();
    second.id = shale_core::FolderId::new();
    state.folders.push(second);
    state.bump_sidebar_generation();
    let folder_count = state.folders.len();
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-delete-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().folders.len(), folder_count - 1);

        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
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
        let folder_name = window.find(("sidebar-folder-name", 0usize)).bounds();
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
            archived: false,
            tags: Vec::new(),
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

fn simulate_drag(
    from: gpui_kit::Point<gpui_kit::Pixels>,
    to: gpui_kit::Point<gpui_kit::Pixels>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    use gpui_kit::InputEvent as _;
    let modifiers = gpui_kit::Modifiers::default();
    window.dispatch_event(
        gpui_kit::MouseMoveEvent {
            position: from,
            pressed_button: None,
            modifiers,
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(
        gpui_kit::MouseDownEvent {
            button: gpui_kit::MouseButton::Left,
            position: from,
            modifiers,
            click_count: 1,
            first_mouse: false,
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(
        gpui_kit::MouseMoveEvent {
            position: to,
            pressed_button: Some(gpui_kit::MouseButton::Left),
            modifiers,
        }
        .to_platform_input(),
        cx,
    );
    window.render_frame(cx);
    window.dispatch_event(
        gpui_kit::MouseUpEvent {
            button: gpui_kit::MouseButton::Left,
            position: to,
            modifiers,
            click_count: 1,
        }
        .to_platform_input(),
        cx,
    );
    window.render_frame(cx);
}

#[gpui_kit::test]
fn sidebar_drag_conversation_to_folder_and_unfile(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let folder = shale_core::Folder::new("Work", 0);
    let conv = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Draggable chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders = vec![folder.clone()];
    state.conversations = vec![conv.clone()];

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let thread_center = window.find("sidebar-thread-0").bounds().center();
        let folder_center = window.find("sidebar-folder-0").bounds().center();

        // Drag conversation onto folder row.
        simulate_drag(thread_center, folder_center, window, cx);
        assert_eq!(
            view.read(cx).state().conversations[0].folder_id,
            Some(folder.id)
        );

        // Now drag it out onto the scroll area below the folder to unfile.
        let moved_center = window.find("sidebar-thread-0").bounds().center();
        let scroll_bounds = window.find("sidebar-thread-scroll").bounds();
        let empty_drop = gpui_kit::point(
            scroll_bounds.center().x,
            scroll_bounds.bottom() - gpui_kit::px(20.),
        );
        simulate_drag(moved_center, empty_drop, window, cx);
        assert_eq!(view.read(cx).state().conversations[0].folder_id, None);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::MoveConversationToFolder { conversation_id, folder_id: Some(fid) }
            if *conversation_id == conv.id && *fid == folder.id
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::MoveConversationToFolder { conversation_id, folder_id: None }
            if *conversation_id == conv.id
    )));
}

#[gpui_kit::test]
fn sidebar_drag_folder_to_reorder_and_keyboard_alt_arrows(cx: &mut TestAppContext) {
    let f1 = shale_core::Folder::new("Alpha", 0);
    let f2 = shale_core::Folder::new("Beta", 1);
    let f3 = shale_core::Folder::new("Gamma", 2);
    let mut state = demo_showcase_state();
    state.folders = vec![f1.clone(), f2.clone(), f3.clone()];
    state.conversations.clear();

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let f0_center = window.find("sidebar-folder-0").bounds().center();
        let f2_center = window.find("sidebar-folder-2").bounds().center();
        simulate_drag(f2_center, f0_center, window, cx);

        let ids_after_drag: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(ids_after_drag, vec![f3.id, f1.id, f2.id]);

        // Focus sidebar list -> first folder (Gamma) -> Alt+Down swaps with Alpha.
        window.press("f6", cx);
        window.press("down", cx);
        assert_eq!(
            view.read(cx).state().sidebar_focus,
            Some(SidebarFocusTarget::Folder(f3.id))
        );
        window.press("alt-down", cx);
        let ids_after_alt_down: Vec<_> =
            view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(ids_after_alt_down, vec![f1.id, f3.id, f2.id]);

        // Alt+Right nests Gamma under Alpha; Alt+Left outdents back to top level.
        window.press("alt-right", cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == f3.id)
                .and_then(|f| f.parent_id),
            Some(f1.id)
        );
        window.press("alt-left", cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == f3.id)
                .and_then(|f| f.parent_id),
            None
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ReorderFolders { .. }))
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::MoveFolder { folder_id, parent_id: Some(pid) }
            if *folder_id == f3.id && *pid == f1.id
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::MoveFolder { folder_id, parent_id: None } if *folder_id == f3.id
    )));
}

#[gpui_kit::test]
fn sidebar_archive_toggle_and_tags_filter_and_tray_crud(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let active = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Active rust note".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: vec!["rust".into()],
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let archived = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Old archived note".into(),
        folder_id: None,
        pinned: false,
        archived: true,
        tags: vec!["legacy".into()],
        preset_id: None,
        created_at: now - chrono::Duration::days(1),
        updated_at: now - chrono::Duration::days(1),
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders.clear();
    state.conversations = vec![active.clone(), archived.clone()];

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().visible_sidebar_conversation_ids(),
            vec![active.id]
        );

        // Toggle archived on via header icon button.
        window.click("sidebar-toggle-archived", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().show_archived);
        assert_eq!(
            view.read(cx).state().visible_sidebar_conversation_ids(),
            vec![active.id, archived.id]
        );

        // Filter by #rust pill.
        window.click("sidebar-tag-filter-1", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().visible_sidebar_conversation_ids(),
            vec![active.id]
        );
        window.click("sidebar-tag-filter-all", cx);
        window.render_frame(cx);

        // Open tray on active chat, add a tag, remove it, and archive it.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-add-tag", cx);
        let tag_input = view.read(cx).tag_input().clone();
        tag_input.update(cx, |s, cx| s.set_value("  #Sprint 4 ", window, cx));
        window.render_frame(cx);
        window.click("sidebar-tag-confirm", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().conversations[0]
                .tags
                .contains(&"sprint-4".to_owned())
        );

        window.click("thread-action-rm-tag-1", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().conversations[0]
                .tags
                .contains(&"sprint-4".to_owned())
        );

        window.click("thread-action-archive", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().conversations[0].archived);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::AddConversationTag { conversation_id, tag }
            if *conversation_id == active.id && tag == "sprint-4"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::RemoveConversationTag { conversation_id, tag }
            if *conversation_id == active.id && tag == "sprint-4"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::ArchiveConversation { conversation_id, archived: true }
            if *conversation_id == active.id
    )));
}

#[gpui_kit::test]
fn sidebar_multiselect_bulk_actions_and_delete_confirmation(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let folder = shale_core::Folder::new("Sprint", 0);
    let convs: Vec<_> = (0..3)
        .map(|i| shale_core::ConversationSummary {
            id: shale_core::ConversationId::new(),
            title: format!("Bulk item {i}"),
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            preset_id: None,
            created_at: now - chrono::Duration::minutes(i),
            updated_at: now - chrono::Duration::minutes(i),
            message_count: 2,
            preview: None,
        })
        .collect();
    let mut state = demo_showcase_state();
    state.folders = vec![folder.clone()];
    state.conversations = convs;

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let cmd_mod = gpui_kit::Modifiers {
            control: true,
            ..gpui_kit::Modifiers::default()
        };
        let shift_mod = gpui_kit::Modifiers {
            shift: true,
            ..gpui_kit::Modifiers::default()
        };
        let p0 = window.find("sidebar-thread-0").bounds().center();
        let p2 = window.find("sidebar-thread-2").bounds().center();
        // Ctrl-click first row, then Shift-click third row -> all 3 selected.
        use gpui_kit::InputEvent as _;
        window.dispatch_event(
            gpui_kit::MouseDownEvent {
                button: gpui_kit::MouseButton::Left,
                position: p0,
                modifiers: cmd_mod,
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: gpui_kit::MouseButton::Left,
                position: p0,
                modifiers: cmd_mod,
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui_kit::MouseDownEvent {
                button: gpui_kit::MouseButton::Left,
                position: p2,
                modifiers: shift_mod,
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: gpui_kit::MouseButton::Left,
                position: p2,
                modifiers: shift_mod,
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 3);
        assert!(window.try_find("sidebar-bulk-bar").is_some());

        // Bulk move via picker.
        window.click("sidebar-bulk-move", cx);
        window.render_frame(cx);
        window.click("sidebar-bulk-folder-0", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .all(|c| c.folder_id == Some(folder.id))
        );

        // Select all again, trigger bulk Delete, cancel first, then accept.
        view.update(cx, |this, cx| {
            this.state.select_all_visible_conversations();
            cx.notify();
        });
        window.render_frame(cx);
        window.click("sidebar-bulk-delete", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-delete-confirm").is_some());
        window.click("delete-confirm-cancel", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().conversations.len(), 3);

        window.click("sidebar-bulk-delete", cx);
        window.render_frame(cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().conversations.is_empty());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::BulkMoveConversationsToFolder { conversation_ids, folder_id: Some(fid) }
            if conversation_ids.len() == 3 && *fid == folder.id
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::BulkDeleteConversations { conversation_ids } if conversation_ids.len() == 3
    )));
}

#[gpui_kit::test]
fn sidebar_organization_controls_fit_at_1024x700_and_140_percent(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let root = shale_core::Folder::new("Engineering", 0);
    let mut child = shale_core::Folder::new("Subfolder", 1);
    child.parent_id = Some(root.id);
    let mut c1 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Zoom test thread".into(),
        folder_id: Some(child.id),
        pinned: false,
        archived: false,
        tags: vec!["rust".into(), "ui".into()],
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let mut c2 = c1.clone();
    c2.id = shale_core::ConversationId::new();
    c2.archived = true;
    c1.tags.push("perf".into());

    let mut state = demo_showcase_state();
    state.ui_font_scale = 1.40;
    state.folders = vec![root, child];
    state.conversations = vec![c1.clone(), c2];
    state.selected_conversation_ids.insert(c1.id);

    let (handle, _view, _commands) = mount_window_with_size(
        cx,
        state,
        gpui_kit::size(gpui_kit::px(1024.), gpui_kit::px(700.)),
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let sidebar = window.find("shale-sidebar").bounds();
        for id in [
            "sidebar-toggle-archived",
            "sidebar-filter-strip",
            "sidebar-bulk-bar",
            "sidebar-folder-0",
            "sidebar-folder-1",
            "sidebar-thread-0",
        ] {
            let b = window.find(id).bounds();
            assert!(
                f32::from(b.left()) >= f32::from(sidebar.left()) - 1.0
                    && f32::from(b.right()) <= f32::from(sidebar.right()) + 1.0,
                "{id} overflowed sidebar horizontally at 1024x700 140%: {b:?} vs {sidebar:?}"
            );
        }
        // Nested subfolder must be indented further right than its parent.
        let parent_left = f32::from(window.find("sidebar-folder-0").bounds().left());
        let child_left = f32::from(window.find("sidebar-folder-1").bounds().left());
        assert!(child_left > parent_left + 8.0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_bulk_bar_count_and_mutation_stay_consistent_under_filters(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let tagged = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Tagged chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: vec!["rust".into()],
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let untagged = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Other chat".into(),
        folder_id: None,
        pinned: true,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(1),
        updated_at: now - chrono::Duration::minutes(1),
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders.clear();
    state.conversations = vec![tagged.clone(), untagged.clone()];
    state.selected_conversation_ids.insert(tagged.id);
    state.selected_conversation_ids.insert(untagged.id);

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);

        // Apply tag filter hiding the untagged chat -> bulk selection/bar must match the 1 visible chat.
        window.click("sidebar-tag-filter-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().selected_conversation_ids.len(),
            1,
            "hidden chat must be pruned from selection when filter changes"
        );
        assert!(
            window
                .find("sidebar-bulk-bar")
                .label()
                .is_some_and(|label| label.contains("1 chat selected"))
        );

        // Pin mutates only the visible tagged chat.
        window.click("sidebar-bulk-pin", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::BulkPinConversations { conversation_ids, pinned: true }
            if conversation_ids == &vec![tagged.id]
    )));
}

#[gpui_kit::test]
fn alt_arrows_step_diff_hunks_when_root_has_focus_and_sidebar_list_does_not(
    cx: &mut TestAppContext,
) {
    let f1 = shale_core::Folder::new("First", 0);
    let f2 = shale_core::Folder::new("Second", 1);
    let mut tree = shale_core::ConversationTree::new(shale_core::Conversation::new("Diff test"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(shale_core::Message::user(conv_id, None, "v1"))
        .unwrap();
    let v1_body = [
        "line 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7", "line 8", "line 9",
        "line 10", "line 11", "line 12",
    ]
    .join("\n");
    let v2_body = [
        "LINE 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7", "line 8", "line 9",
        "line 10", "line 11", "LINE 12",
    ]
    .join("\n");
    let a1 = tree
        .insert_message(shale_core::Message::assistant(
            conv_id,
            Some(u1),
            shale_core::ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:demo.rs\n{v1_body}\n```"),
            shale_core::MessageStatus::Complete,
        ))
        .unwrap();
    let u2 = tree
        .insert_message(shale_core::Message::user(conv_id, Some(a1), "v2"))
        .unwrap();
    let _a2 = tree
        .insert_message(shale_core::Message::assistant(
            conv_id,
            Some(u2),
            shale_core::ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:demo.rs\n{v2_body}\n```"),
            shale_core::MessageStatus::Complete,
        ))
        .unwrap();

    let mut state = demo_showcase_state();
    state.folders = vec![f1.clone(), f2.clone()];
    state.conversations.clear();
    state.active_tree = Some(tree);
    state.sidebar_focus = Some(SidebarFocusTarget::Folder(f2.id));
    state.artifact_pane.open = true;
    state.artifact_pane.selected_artifact_id = Some("file:demo.rs".to_owned());
    state.artifact_pane.selected_version_idx = 1;
    state.artifact_pane.view_mode = shale_ui::ArtifactViewMode::UnifiedDiff;
    let initial_hunk = state.artifact_pane.active_hunk_idx;

    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Focus root (not sidebar_list_focus).
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.render_frame(cx);

        window.press("alt-down", cx);
        let ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(
            ids,
            vec![f1.id, f2.id],
            "Alt+Down with root focus must not reorder folders"
        );
        assert_ne!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            initial_hunk,
            "Alt+Down with root focus and open diff pane must step diff hunks"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_cross_parent_folder_drop_and_optimistic_delete_and_tag_limit(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let parent = shale_core::Folder::new("Parent", 0);
    let mut child = shale_core::Folder::new("Child", 1);
    child.parent_id = Some(parent.id);
    let sibling = shale_core::Folder::new("TopSibling", 2);
    let mut full = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Full tag chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: (0..shale_core::MAX_TAGS_PER_CONVERSATION)
            .map(|i| format!("t{i:02}"))
            .collect(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders = vec![parent.clone(), child.clone(), sibling];
    state.conversations = vec![full.clone()];

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Drag Child (nested under Parent) onto TopSibling (top-level) -> reparents & reorders.
        let child_center = window.find("sidebar-folder-1").bounds().center();
        let sibling_center = window.find("sidebar-folder-2").bounds().center();
        simulate_drag(child_center, sibling_center, window, cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == child.id)
                .and_then(|f| f.parent_id),
            None
        );

        // Re-nest Child under Parent, then optimistically delete Parent -> Child.parent_id clears.
        view.update(cx, |this, cx| {
            if let Some(f) = this.state.folders.iter_mut().find(|f| f.id == child.id) {
                f.parent_id = Some(parent.id);
            }
            this.state.bump_sidebar_generation();
            cx.notify();
        });
        window.render_frame(cx);
        window.hover("sidebar-folder-0", cx);
        window.click("sidebar-folder-delete-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .state()
                .folders
                .iter()
                .find(|f| f.id == child.id)
                .and_then(|f| f.parent_id),
            None,
            "optimistic folder delete must clear parent_id on direct children"
        );

        // Adding a 21st tag warns instead of evicting an existing tag.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-add-tag", cx);
        let tag_input = view.read(cx).tag_input().clone();
        tag_input.update(cx, |s, cx| s.set_value("aaa", window, cx));
        window.render_frame(cx);
        window.click("sidebar-tag-confirm", cx);
        window.render_frame(cx);
        full.tags = view.read(cx).state().conversations[0].tags.clone();
        assert_eq!(full.tags.len(), shale_core::MAX_TAGS_PER_CONVERSATION);
        assert!(!full.tags.contains(&"aaa".to_owned()));
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Tag limit reached")
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::MoveFolder { folder_id, parent_id: None } if *folder_id == child.id
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::ReorderFolders { .. }))
    );
    assert!(!cmds.iter().any(|c| matches!(
        c,
        AppCommand::AddConversationTag { tag, .. } if tag == "aaa"
    )));
}

#[gpui_kit::test]
fn sidebar_keyboard_only_bulk_select_and_move_archive_flow(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let folder = shale_core::Folder::new("Sprint", 0);
    let mut c0 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Pinned chat".into(),
        folder_id: None,
        pinned: true,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let c1 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Today chat A".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(1),
        updated_at: now - chrono::Duration::minutes(1),
        message_count: 1,
        preview: None,
    };
    let c2 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Today chat B".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(2),
        updated_at: now - chrono::Duration::minutes(2),
        message_count: 1,
        preview: None,
    };
    let c3 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Today chat C".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(3),
        updated_at: now - chrono::Duration::minutes(3),
        message_count: 1,
        preview: None,
    };
    c0.pinned = true;

    let mut state = demo_showcase_state();
    state.folders = vec![folder.clone()];
    state.conversations = vec![c0.clone(), c1.clone(), c2.clone(), c3.clone()];
    // Make c1 the open chat so F6 -> down starts cleanly from c1.
    let mut active_conv = shale_core::Conversation::new(&c1.title);
    active_conv.id = c1.id;
    state.active_tree = Some(shale_core::ConversationTree::new(active_conv));

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Move focus from composer to sidebar list via F6, arrow up to c0, toggle with Space.
        window.press("f6", cx);
        window.press("up", cx);
        // Folder row sits between c0 (pinned) and c1 (today); press up again to reach c0.
        window.press("up", cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(c0.id));

        window.press("space", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 1);
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c0.id)
        );
        assert!(window.try_find("sidebar-bulk-bar").is_some());

        // Pressing Space a second time deselects c0 and hides the bulk bar.
        window.press("space", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        assert!(window.try_find("sidebar-bulk-bar").is_none());

        // Shift+Down from c0 skips the folder row and selects c0 + c1; another Shift+Down adds c2.
        window.press("shift-down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(c1.id));
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c0.id)
        );
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c1.id)
        );

        window.press("shift-down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().sidebar_focus, thread(c2.id));
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 3);
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c2.id)
        );

        // Open Shift+F10 action tray on selected chat c2 -> "Deselect" button is reachable via Tab.
        window.press("shift-f10", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, Some(c2.id));
        assert_eq!(
            window.find("thread-action-select").label(),
            Some("Deselect chat")
        );
        // Tab #1 = Pin, Tab #2 = Select/Deselect.
        window.press("tab", cx);
        window.press("tab", cx);
        window.render_frame(cx);
        assert_eq!(window.find("thread-action-select").focused(), Some(true));
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, None);
        assert!(
            !view
                .read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c2.id)
        );
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);

        // Open Shift+F10 again on c2 -> label switches back to "Select chat", Enter re-selects it.
        window.press("shift-f10", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("thread-action-select").label(),
            Some("Select chat")
        );
        window.press("tab", cx);
        window.press("tab", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c2.id)
        );
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 3);

        // Tabbing directly onto a sidebar row and pressing Space toggles selection without
        // opening the chat or moving focus to the composer.
        tab_to("sidebar-thread-0", window, cx);
        window.press("space", cx);
        window.render_frame(cx);
        assert!(
            !view
                .read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c0.id),
            "Space on a Tab-focused conversation row must toggle selection"
        );
        assert!(
            !view
                .read(cx)
                .composer_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            "Space on a Tab-focused conversation row must not open the chat into composer"
        );
        // Now c1 and c2 are selected. Use keyboard-only Tab + Enter to bulk Move into Sprint.
        tab_to("sidebar-bulk-move", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().bulk_move_picker_open);
        tab_to("sidebar-bulk-folder-0", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        assert!(!view.read(cx).state().bulk_move_picker_open);
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .filter(|c| c.id == c1.id || c.id == c2.id)
                .all(|c| c.folder_id == Some(folder.id))
        );

        // Focus returned to the sidebar list; select c2 + c3 via keyboard and bulk Archive.
        view.update(cx, |v, _| {
            v.state_mut()
                .focus_sidebar_row(SidebarFocusTarget::Conversation(c3.id));
        });
        window.press("shift-up", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c3.id)
        );
        assert!(
            view.read(cx)
                .state()
                .selected_conversation_ids
                .contains(&c2.id)
        );
        tab_to("sidebar-bulk-archive", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        assert!(
            view.read(cx)
                .state()
                .conversations
                .iter()
                .filter(|c| c.id == c2.id || c.id == c3.id)
                .all(|c| c.archived)
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::BulkMoveConversationsToFolder { conversation_ids, folder_id: Some(fid) }
            if conversation_ids.len() == 2
                && conversation_ids.contains(&c1.id)
                && conversation_ids.contains(&c2.id)
                && *fid == folder.id
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::BulkArchiveConversations { conversation_ids, archived: true }
            if conversation_ids.len() == 2
                && conversation_ids.contains(&c2.id)
                && conversation_ids.contains(&c3.id)
    )));
}

#[gpui_kit::test]
fn sidebar_space_and_shift_arrows_respect_text_inputs_and_buttons(cx: &mut TestAppContext) {
    let now = chrono::Utc::now();
    let c0 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Alpha chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let c1 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Beta chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(1),
        updated_at: now - chrono::Duration::minutes(1),
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders.clear();
    state.conversations = vec![c0.clone(), c1];

    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, _| {
            v.state_mut()
                .focus_sidebar_row(SidebarFocusTarget::Conversation(c0.id));
        });

        // 1. Sidebar search input: Space and Shift+Down/Up must not select conversations.
        let search = view.read(cx).sidebar_search_input().clone();
        search.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        window.press("space", cx);
        window.press("shift-down", cx);
        window.press("shift-up", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());

        // 2. Inline rename input: Space and Shift+Down must not select conversations.
        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.click("thread-action-rename", cx);
        window.render_frame(cx);
        window.press("space", cx);
        window.press("shift-down", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        window.click("sidebar-rename-cancel", cx);
        window.render_frame(cx);

        // 3. Inline tag input: Space and Shift+Down must not select conversations.
        //    Cancelling inline rename leaves the row's action tray open.
        window.click("thread-action-add-tag", cx);
        window.render_frame(cx);
        window.press("space", cx);
        window.press("shift-down", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        window.press("escape", cx);
        window.render_frame(cx);

        // 4. Space on a focused bulk bar button activates that button, not row selection.
        window.press("space", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 1);
        tab_to("sidebar-bulk-move", window, cx);
        window.press("space", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().bulk_move_picker_open,
            "Space on focused Move button must open the bulk move picker"
        );
        assert_eq!(
            view.read(cx).state().selected_conversation_ids.len(),
            1,
            "Space on focused Move button must not toggle the focused sidebar row"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_double_escape_preserves_selection_from_bulk_move_picker_and_dismiss_overlay_works_across_panes(
    cx: &mut TestAppContext,
) {
    let now = chrono::Utc::now();
    let folder = shale_core::Folder::new("Work", 0);
    let c0 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "First chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now,
        updated_at: now,
        message_count: 1,
        preview: None,
    };
    let c1 = shale_core::ConversationSummary {
        id: shale_core::ConversationId::new(),
        title: "Second chat".into(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: now - chrono::Duration::minutes(1),
        updated_at: now - chrono::Duration::minutes(1),
        message_count: 1,
        preview: None,
    };
    let mut state = demo_showcase_state();
    state.folders = vec![folder];
    state.conversations = vec![c0.clone(), c1];

    let (handle, view, _commands) = mount_window(cx, state);
    let editing_id = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);

            // 1. Double-Escape flow from sidebar bulk Move picker.
            window.press("f6", cx);
            view.update(cx, |v, _| {
                v.state_mut()
                    .focus_sidebar_row(SidebarFocusTarget::Conversation(c0.id));
            });
            window.press("space", cx);
            window.press("shift-down", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);

            window.click("sidebar-bulk-move", cx);
            window.render_frame(cx);
            assert!(view.read(cx).state().bulk_move_picker_open);
            assert!(window.try_find("sidebar-bulk-folder-0").is_some());
            assert!(window.try_find("sidebar-bulk-unfile").is_some());

            // First Escape closes ONLY bulk_move_picker_open, preserving selection.
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(!view.read(cx).state().bulk_move_picker_open);
            assert!(window.try_find("sidebar-bulk-folder-0").is_none());
            assert!(window.try_find("sidebar-bulk-unfile").is_none());
            assert_eq!(
                view.read(cx).state().selected_conversation_ids.len(),
                2,
                "first Escape from bulk Move picker must preserve selected conversations"
            );
            assert!(window.try_find("sidebar-bulk-bar").is_some());

            // Second Escape clears selection.
            window.press("escape", cx);
            window.render_frame(cx);
            assert!(view.read(cx).state().selected_conversation_ids.is_empty());
            assert!(window.try_find("sidebar-bulk-bar").is_none());

            // 2. Cross-pane DismissOverlay closes tagging_conversation_id and bulk_move_picker_open
            //    while focus is outside the sidebar (composer), without discarding Edit & Branch.
            window.press(&mod_shortcut("e"), cx);
            window.render_frame(cx);
            let editing_id = view
                .read(cx)
                .state()
                .editing_message_id
                .expect("Edit & Branch active");

            // Open tag input, then move focus to composer (outside sidebar).
            window.hover("sidebar-thread-0", cx);
            window.click("sidebar-thread-menu-0", cx);
            window.click("thread-action-add-tag", cx);
            window.render_frame(cx);
            assert_eq!(view.read(cx).state().tagging_conversation_id, Some(c0.id));

            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |input, cx| input.focus(window, cx));
            window.render_frame(cx);
            assert!(composer.read(cx).focus_handle(cx).is_focused(window));
            editing_id
        })
        .unwrap();

    // `DismissOverlay` runs on the focused pane (composer, outside sidebar).
    cx.dispatch_action(handle.into(), shale_ui::actions::DismissOverlay);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().tagging_conversation_id,
            None,
            "DismissOverlay must close tagging_conversation_id even when focus is outside sidebar"
        );
        assert_eq!(view.read(cx).state().active_thread_menu_id, None);
        assert_eq!(
            view.read(cx).state().editing_message_id,
            Some(editing_id),
            "DismissOverlay closing tag editor must not also cancel Edit & Branch"
        );

        // Select both chats, open bulk Move picker, move focus to composer (outside sidebar).
        view.update(cx, |v, cx| {
            v.state_mut().select_all_visible_conversations();
            v.state_mut().bulk_move_picker_open = true;
            cx.notify();
        });
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(composer.read(cx).focus_handle(cx).is_focused(window));
        assert!(view.read(cx).state().bulk_move_picker_open);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);
    })
    .unwrap();

    // First DismissOverlay closes bulk_move_picker_open while preserving selection & edit.
    cx.dispatch_action(handle.into(), shale_ui::actions::DismissOverlay);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().bulk_move_picker_open,
            "DismissOverlay must close bulk_move_picker_open even when focus is outside sidebar"
        );
        assert_eq!(
            view.read(cx).state().selected_conversation_ids.len(),
            2,
            "DismissOverlay closing bulk Move picker must preserve selected conversations"
        );
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));
    })
    .unwrap();

    // Second DismissOverlay clears selection without cancelling Edit & Branch.
    cx.dispatch_action(handle.into(), shale_ui::actions::DismissOverlay);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        assert_eq!(view.read(cx).state().editing_message_id, Some(editing_id));

        // Also verify literal Escape while focus is in composer follows the same two-step flow.
        view.update(cx, |v, cx| {
            v.state_mut().select_all_visible_conversations();
            v.state_mut().bulk_move_picker_open = true;
            cx.notify();
        });
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().bulk_move_picker_open);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());

        // When the sidebar is collapsed, Escape must fall back to the root focus handle rather
        // than targeting the unmounted sidebar list focus handle.
        view.update(cx, |v, cx| {
            v.state_mut().select_all_visible_conversations();
            v.state_mut().bulk_move_picker_open = true;
            v.state_mut().sidebar_collapsed = true;
            cx.notify();
        });
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().bulk_move_picker_open);
        assert_eq!(view.read(cx).state().selected_conversation_ids.len(), 2);
        assert!(
            view.read(cx).focus_handle(cx).is_focused(window),
            "Escape with collapsed sidebar must focus root focus_handle instead of unmounted sidebar list"
        );
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().selected_conversation_ids.is_empty());
        assert!(view.read(cx).focus_handle(cx).is_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn folder_move_shortcuts_custom_rebind_unbind_and_non_interference_with_diff_hunks(
    cx: &mut TestAppContext,
) {
    use shale_core::shortcut::{KeymapBindingTarget, KeymapOverrideBlock};
    use std::collections::BTreeMap;

    let f1 = shale_core::Folder::new("Alpha", 0);
    let f2 = shale_core::Folder::new("Beta", 1);

    // Build a two-revision Rust artifact with multiple separated hunks so NextDiffHunk/PrevDiffHunk move visibly.
    let v1_body = (1..=40)
        .map(|i| format!("let line_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let v2_body = (1..=40)
        .map(|i| {
            if i == 2 || i == 35 {
                format!("let line_{i} = {};", i * 100)
            } else {
                format!("let line_{i} = {i};")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let conv = Conversation::new("Diff vs folders");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "v1"))
        .unwrap();
    let a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:demo.rs\n{v1_body}\n```"),
            MessageStatus::Complete,
        ))
        .unwrap();
    let u2 = tree
        .insert_message(Message::user(conv_id, Some(a1), "v2"))
        .unwrap();
    tree.insert_message(Message::assistant(
        conv_id,
        Some(u2),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        format!("```rust:demo.rs\n{v2_body}\n```"),
        MessageStatus::Complete,
    ))
    .unwrap();

    let mut state = demo_showcase_state();
    state.folders = vec![f1.clone(), f2.clone()];
    state.conversations.clear();
    state.active_tree = Some(tree);
    state.sidebar_focus = Some(SidebarFocusTarget::Folder(f1.id));
    state.artifact_pane.open = true;
    state.artifact_pane.selected_artifact_id = Some("file:demo.rs".to_owned());
    state.artifact_pane.selected_version_idx = 1;
    state.artifact_pane.view_mode = shale_ui::ArtifactViewMode::UnifiedDiff;

    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Cheat sheet displays Move folder up/down, Indent/outdent folder, and Previous/next diff hunk independently.
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("cheatsheet-row-Move folder up / down")
                .is_some()
        );
        assert!(
            window
                .try_find("cheatsheet-row-Indent / outdent folder")
                .is_some()
        );
        assert!(
            window
                .try_find("cheatsheet-row-Previous / next diff hunk")
                .is_some()
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 2. Rebind MoveFolderDown to Alt+Shift+Down: sidebar uses new chord, while Alt+Down on root still steps diff hunks.
        let mut prefs = view.read(cx).state().to_preferences();
        prefs.keybindings = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([(
                "alt-shift-down".to_owned(),
                KeymapBindingTarget::action("shale::MoveFolderDown"),
            )]),
        }];
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Focus sidebar list on Alpha -> Alt+Shift+Down swaps Alpha and Beta; diff hunk stays unchanged.
        let hunk_before = view.read(cx).state().artifact_pane.active_hunk_idx;
        window.click(("sidebar-folder-name", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(window.find("sidebar-thread-scroll").focused(), Some(true));
        assert_eq!(
            view.read(cx).state().sidebar_focus,
            Some(SidebarFocusTarget::Folder(f1.id))
        );
        window.press("alt-shift-down", cx);
        window.render_frame(cx);
        let ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![f2.id, f1.id]);
        assert_eq!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            hunk_before,
            "custom MoveFolderDown chord must not disturb diff hunk index"
        );

        // Focus root (outside sidebar) -> Alt+Down steps diff hunk and does not touch folders.
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.press("alt-down", cx);
        window.render_frame(cx);
        let hunk_after_down = view.read(cx).state().artifact_pane.active_hunk_idx;
        assert_ne!(
            hunk_after_down, hunk_before,
            "NextDiffHunk must still advance on Alt+Down after MoveFolderDown is rebound"
        );
        let ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![f2.id, f1.id]);

        // 3. Verify Settings -> Keyboard shortcuts renders independent rows for MoveFolderUp and PrevDiffHunk.
        view.update(cx, |v, cx| {
            v.state_mut().settings_tab = SettingsTab::Keybindings;
            v.set_mode(AppMode::Settings, window, cx);
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("keybinding-row-shale::MoveFolderUp")
                .is_some()
        );
        assert!(
            window
                .try_find("keybinding-row-shale::PrevDiffHunk")
                .is_some()
        );
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Chat, window, cx);
        });
        window.render_frame(cx);

        // Apply legacy null unbind on MoveFolderUp via PreferencesLoaded (`"alt-up": null`).
        let mut prefs_unbind_folder = view.read(cx).state().to_preferences();
        prefs_unbind_folder.keybindings = vec![KeymapOverrideBlock {
            context: Some("Shale > ShaleSidebarList".to_owned()),
            bindings: BTreeMap::from([("alt-up".to_owned(), KeymapBindingTarget::NoAction)]),
        }];
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: prefs_unbind_folder,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Focus sidebar list on Alpha (currently index 1) -> Alt+Up does NOT move Alpha up.
        window.click(("sidebar-folder-name", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(window.find("sidebar-thread-scroll").focused(), Some(true));
        assert_eq!(
            view.read(cx).state().sidebar_focus,
            Some(SidebarFocusTarget::Folder(f1.id))
        );
        window.press("alt-up", cx);
        window.render_frame(cx);
        let ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(
            ids,
            vec![f2.id, f1.id],
            "unbound MoveFolderUp must not reorder folders on Alt+Up"
        );
        assert_eq!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            hunk_after_down,
            "legacy null unbind in sidebar list must not trigger PrevDiffHunk"
        );

        // Focus root -> Alt+Up STILL triggers PrevDiffHunk back to hunk_before!
        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.press("alt-up", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            hunk_before,
            "unbinding MoveFolderUp must not interfere with PrevDiffHunk"
        );

        // 4. Reverse: unbind PrevDiffHunk in Shale -> Alt+Up on root does not step diff hunk,
        //    while Alt+Up in sidebar list STILL triggers MoveFolderUp!
        window.press("alt-down", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            hunk_after_down
        );
        let mut prefs_unbind_diff = view.read(cx).state().to_preferences();
        prefs_unbind_diff.keybindings = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([("alt-up".to_owned(), KeymapBindingTarget::NoAction)]),
        }];
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: prefs_unbind_diff,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.press("alt-up", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.active_hunk_idx,
            hunk_after_down,
            "unbound PrevDiffHunk must not step diff hunks on Alt+Up"
        );

        window.click(("sidebar-folder-name", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(window.find("sidebar-thread-scroll").focused(), Some(true));
        assert_eq!(
            view.read(cx).state().sidebar_focus,
            Some(SidebarFocusTarget::Folder(f1.id))
        );
        window.press("alt-up", cx);
        window.render_frame(cx);
        let ids: Vec<_> = view.read(cx).state().folders.iter().map(|f| f.id).collect();
        assert_eq!(
            ids,
            vec![f1.id, f2.id],
            "unbinding PrevDiffHunk must not interfere with MoveFolderUp in sidebar list"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_archive_active_conversation_with_open_tray_restores_focus(cx: &mut TestAppContext) {
    use shale_core::shortcut::{KeymapBindingTarget, KeymapOverrideBlock};
    use std::collections::BTreeMap;

    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    let active_id = state.active_conversation_id().expect("active chat");
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // Bind a custom shortcut to ArchiveActiveConversation so we test BOTH Command Palette
        // and direct keyboard shortcut dispatch while the sidebar action tray holds focus.
        let mut prefs = view.read(cx).state().to_preferences();
        prefs.keybindings = vec![KeymapOverrideBlock {
            context: None,
            bindings: BTreeMap::from([(
                "alt-shift-a".to_owned(),
                KeymapBindingTarget::action("shale::ArchiveActiveConversation"),
            )]),
        }];
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded { preferences: prefs },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // 1. Focus the active chat in the sidebar list and open its action tray with Shift+F10.
        window.press("f6", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.state
                .focus_sidebar_row(SidebarFocusTarget::Conversation(active_id));
            cx.notify();
        });
        window.render_frame(cx);
        window.press("shift-f10", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, Some(active_id));
        assert_eq!(
            window.find("sidebar-thread-action-tray").focused(),
            Some(true),
            "Shift+F10 must move focus into the open action tray"
        );

        // Trigger Archive / unarchive active chat from the Command Palette while the tray is open.
        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |s, cx| {
            s.set_value("Archive / unarchive active chat", window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().active_thread_menu_id, None);
        assert!(window.try_find("sidebar-thread-action-tray").is_none());
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::ArchiveConversation {
                conversation_id,
                archived: true
            } if *conversation_id == active_id
        )));
        assert_eq!(
            window.find("sidebar-thread-scroll").focused(),
            Some(true),
            "archiving from Command Palette while tray is open must restore focus to sidebar list"
        );

        // Subsequent workspace shortcut must immediately reach ShaleRootView (focus not stranded).
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().keyboard_cheatsheet_open,
            "workspace shortcuts must work immediately after archiving closes the sidebar tray"
        );
        window.press("escape", cx);
        window.render_frame(cx);

        // 2. Show archived chats, reopen the tray on the active chat, and trigger unarchive via
        //    the direct custom shortcut (Alt+Shift+A) while sidebar_tray_focus is focused.
        view.update(cx, |v, cx| {
            v.state.show_archived = true;
            v.state.bump_sidebar_generation();
            v.state
                .focus_sidebar_row(SidebarFocusTarget::Conversation(active_id));
            cx.notify();
        });
        window.render_frame(cx);
        window.press("shift-f10", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_thread_menu_id, Some(active_id));
        assert_eq!(
            window.find("sidebar-thread-action-tray").focused(),
            Some(true)
        );

        commands.lock().unwrap().clear();
        window.press("alt-shift-a", cx);
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().active_thread_menu_id, None);
        assert!(window.try_find("sidebar-thread-action-tray").is_none());
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::ArchiveConversation {
                conversation_id,
                archived: false
            } if *conversation_id == active_id
        )));
        assert_eq!(
            window.find("sidebar-thread-scroll").focused(),
            Some(true),
            "archiving via direct shortcut while tray is open must restore focus to sidebar list"
        );
        window.press(&mod_shortcut("/"), cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().keyboard_cheatsheet_open,
            "workspace shortcuts must keep working after shortcut-triggered archive closes tray"
        );
    })
    .unwrap();
}
