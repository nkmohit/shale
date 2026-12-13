//! Headless GPUI interaction, keyboard ergonomics, and virtualization tests for `shale-ui`.

extern crate gpui_kit as gpui;

use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui_kit::base::Root;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, point, px, size};
use shale_core::{
    AppCommand, ArenaColumn, ArenaSession, CoreEvent, MessageStatus, ModelParams,
    NotificationLevel, ProviderKind, ResponseLatency, Role, TokenUsage, ToolApprovalState,
};
use shale_ui::{
    AppMode, CommandCallback, SettingsTab, ShaleRootView, apply_zed_theme_json,
    benchmark_10k_state, demo_showcase_state, register_keybindings,
};

fn mod_shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("cmd-{key}")
    } else {
        format!("ctrl-{key}")
    }
}

fn mount_window(
    cx: &mut TestAppContext,
    state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });

    let mut content = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");
    (handle, view, captured)
}

#[gpui_kit::test]
fn mode_switching_cycles_all_workspace_modes(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(window.try_find("shale-thread-pane").is_some());

        window.click("mode-arena", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(window.try_find("shale-arena-view").is_some());

        window.click("mode-quick-ask", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::QuickAsk);
        assert!(window.try_find("shale-quick-ask-card").is_some());

        window.click("mode-settings", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert!(window.try_find("shale-settings-view").is_some());

        window.click("mode-chat", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();
}

#[gpui_kit::test]
fn sidebar_and_inspector_collapse_and_expand(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());
        assert!(window.try_find("shale-inspector").is_some());

        window.click("toggle-sidebar", cx);
        assert!(view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar-collapsed").is_some());

        window.click("toggle-sidebar", cx);
        assert!(!view.read(cx).state().sidebar_collapsed);
        assert!(window.try_find("shale-sidebar").is_some());

        window.click("toggle-inspector", cx);
        assert!(view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_none());

        window.click("toggle-inspector", cx);
        assert!(!view.read(cx).state().inspector_collapsed);
        assert!(window.try_find("shale-inspector").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn branch_switcher_emits_command_and_updates_active_path(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        window.click("branch-prev", cx);
        assert_eq!(view.read(cx).state().active_message_count(), 2);
        assert_eq!(window.find("branch-counter").label(), Some("1/3"));

        window.click("branch-next", cx);
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));
    })
    .unwrap();

    let recorded = commands.lock().unwrap();
    let switch_cmds: Vec<isize> = recorded
        .iter()
        .filter_map(|cmd| match cmd {
            AppCommand::SwitchBranch { delta, .. } => Some(*delta),
            _ => None,
        })
        .collect();
    assert_eq!(switch_cmds, vec![-1, 1]);
}

#[gpui_kit::test]
fn mcp_approve_and_deny_emit_typed_commands(cx: &mut TestAppContext) {
    let (handle_a, view_a, commands_a) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle_a.into(), |_, window, cx| {
        let scroller = view_a.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.click("mcp-approve-btn", cx);

        let last_msg = view_a
            .read(cx)
            .state()
            .active_messages()
            .last()
            .copied()
            .expect("last message");
        assert!(
            last_msg
                .tool_calls
                .iter()
                .all(|tc| tc.approval == ToolApprovalState::Approved)
        );
    })
    .unwrap();
    assert!(
        commands_a
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::ApproveToolCall { .. }))
    );

    let (handle_d, view_d, commands_d) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle_d.into(), |_, window, cx| {
        let scroller = view_d.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        window.click("mcp-deny-btn", cx);

        let last_msg = view_d
            .read(cx)
            .state()
            .active_messages()
            .last()
            .copied()
            .expect("last message");
        assert!(
            last_msg
                .tool_calls
                .iter()
                .any(|tc| matches!(tc.approval, ToolApprovalState::Denied { .. }))
        );
    })
    .unwrap();
    assert!(
        commands_d
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::DenyToolCall { .. }))
    );
}

#[gpui_kit::test]
fn theme_toggle_and_live_zed_theme_json_import(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(cx.theme().is_dark());
        let dark_bg = cx.theme().background;

        window.click("toggle-theme", cx);
        assert!(!cx.theme().is_dark());
        assert!(!view.read(cx).state().is_dark);
        assert_ne!(cx.theme().background, dark_bg);

        window.click("toggle-theme", cx);
        assert!(cx.theme().is_dark());

        let zed_json = r##"{
            "name": "Nord Test",
            "themes": [{
                "name": "Nord Polar",
                "appearance": "dark",
                "style": {
                    "background": "#2e3440ff",
                    "surface.background": "#3b4252ff",
                    "text": "#eceff4ff",
                    "text.muted": "#d8dee9ff",
                    "border": "#4c566aff",
                    "text.accent": "#88c0d0ff"
                }
            }]
        }"##;
        let imported = apply_zed_theme_json(zed_json, cx).expect("parse Zed theme");
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "Nord Polar");
        assert_ne!(cx.theme().background, dark_bg);
        window.render_frame(cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn virtualized_10000_variable_height_messages_mount_and_scroll(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let scrolled_mid = scroller.update(cx, |s, cx| s.scroll_to_item(5_000, cx));
        assert!(scrolled_mid);
        window.render_frame(cx);
        assert_eq!(scroller.read(cx).logical_scroll_top().item_ix, 5_000);

        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        assert!(scroller.read(cx).is_following_tail());
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_four_column_streaming_pick_winner_and_sync_scroll_toggle(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.arena_sync_scroll = true;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-arena-view").is_some());

        // Start a fresh 4-column Arena session via CoreEvent and stream deltas into all 4 columns.
        let cols = vec![
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::Ollama, "llama3.3:70b", ModelParams::default()),
        ];
        let session = ArenaSession::new("Compare lock-free queues in Rust", cols).unwrap();
        let session_id = session.id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for col_idx in 0..4 {
                let long_body = format!(
                    "Column {col_idx} answer:\n\n{}",
                    (0..28)
                        .map(|i| format!("- Step {i}: bounded ring buffer design note\n"))
                        .collect::<String>()
                );
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index: col_idx,
                        text_delta: long_body,
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index: col_idx,
                        usage: Some(TokenUsage {
                            input_tokens: 120,
                            output_tokens: 240,
                            reasoning_tokens: 0,
                            cached_tokens: 0,
                        }),
                        latency: Some(ResponseLatency::from_metrics(
                            140 + (col_idx as u64) * 30,
                            2100,
                            240,
                        )),
                        cost_usd: Some(0.004),
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        // Verify all 4 columns streamed and finished.
        let sess = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .expect("arena session");
        assert_eq!(sess.columns.len(), 4);
        assert!(
            sess.columns
                .iter()
                .all(|c| c.status == MessageStatus::Complete)
        );

        // Pick column 2 as winner via button click.
        window.click("arena-pick-winner-2", cx);
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            Some(2)
        );
        assert!(window.try_find("arena-copy-winner").is_some());
        assert!(window.try_find("arena-continue-winner").is_some());

        // Cycle column 1 model via header picker.
        let before_model = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .unwrap()
            .columns[1]
            .model_id
            .clone();
        window.click("arena-col-model-1", cx);
        let after_model = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .unwrap()
            .columns[1]
            .model_id
            .clone();
        assert_ne!(before_model, after_model);

        // Copy winner emits a Success notification toast.
        window.click("arena-copy-winner", cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|t| t.title == "Copied winner" && t.level == NotificationLevel::Success)
        );

        // Test Sync Scroll ON: scrolling column 0 proportionally syncs columns 1..3.
        let h0 = view.read(cx).arena_scroll_handle(0).unwrap().clone();
        h0.set_offset(point(px(0.), px(-120.)));
        window.render_frame(cx);
        for col_idx in 1..4 {
            let other_y = f32::from(
                view.read(cx)
                    .arena_scroll_handle(col_idx)
                    .unwrap()
                    .offset()
                    .y,
            );
            assert!(
                other_y < -10.0,
                "expected column {col_idx} to sync scroll when enabled, got {other_y}"
            );
        }

        // Toggle Sync Scroll OFF: scrolling column 0 must NOT move column 1.
        window.click("arena-sync-scroll", cx);
        assert!(!view.read(cx).state().arena_sync_scroll);
        let col1_before = f32::from(view.read(cx).arena_scroll_handle(1).unwrap().offset().y);
        h0.set_offset(point(px(0.), px(-10.)));
        window.render_frame(cx);
        let col1_after = f32::from(view.read(cx).arena_scroll_handle(1).unwrap().offset().y);
        assert!(
            (col1_before - col1_after).abs() < 0.5,
            "expected column 1 to remain stationary when sync scroll is off"
        );

        // Continue winner in chat emits PromoteQuickAsk and switches to Chat mode.
        window.click("arena-continue-winner", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::PickArenaWinner {
            column_index: 2,
            ..
        }
    )));
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. }))
    );
}

#[gpui_kit::test]
fn quick_ask_input_streaming_reply_promote_and_esc_dismiss(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("mode-quick-ask", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::QuickAsk);
        assert!(window.try_find("shale-quick-ask-card").is_some());

        // Update Quick Ask prompt and stream a live response chunk.
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("How does SQLite WAL mode work?", window, cx);
            s.focus(window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask.is_streaming = true;
            v.state_mut().quick_ask.response = "WAL appends frames to `-wal` ".into();
            v.state_mut()
                .quick_ask
                .response
                .push_str("so readers never block writers.");
            v.state_mut().quick_ask.is_streaming = false;
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.prompt,
            "How does SQLite WAL mode work?"
        );

        // Promote to full Chat emits PromoteQuickAsk and switches to Chat.
        window.click("quick-ask-promote", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);

        // Re-open Quick Ask and dismiss via Escape key even while Input is focused.
        window.click("mode-quick-ask", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::QuickAsk);
        window.press("escape", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::PromoteQuickAsk { prompt, response, .. }
        if prompt == "How does SQLite WAL mode work?" && response.contains("readers never block writers")
    )));
}

#[gpui_kit::test]
fn command_palette_open_filter_keyboard_nav_and_execute(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().command_palette_open);

        // Open palette via Cmd/Ctrl-K
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(window.try_find("shale-command-palette").is_some());
        assert_eq!(view.read(cx).state().command_palette_selected, 0);

        // Move selection with Down / Up arrows: 0 -> 1 -> 2 -> 1 ("Open 4-Model Arena")
        window.press("down", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 1);
        window.press("down", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 2);
        window.press("up", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 1);

        // Execute selected action with Enter -> opens Arena mode
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);

        // Re-open palette, filter for "Shale Light", execute with Enter -> switches theme
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        let pal_input = view.read(cx).palette_input().clone();
        pal_input.update(cx, |s, cx| s.set_value("Shale Light", window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert!(!view.read(cx).state().is_dark);
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_filter_chips_and_enter_jump_to_conversation(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("shift-f"), cx);
        assert!(view.read(cx).state().global_search_open);
        assert!(window.try_find("shale-global-search").is_some());
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 4);

        // Filter to User only -> 2 hits
        window.click("search-filter-user", cx);
        let user_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(user_hits.len(), 2);
        assert!(user_hits.iter().all(|h| h.role == Role::User));

        // Filter to Assistant only -> 2 hits
        window.click("search-filter-assistant", cx);
        let assistant_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(assistant_hits.len(), 2);
        assert!(assistant_hits.iter().all(|h| h.role == Role::Assistant));

        // Reset to All then toggle Has Code -> 2 code-bearing hits
        window.click("search-filter-all", cx);
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 4);
        window.click("search-filter-has-code", cx);
        assert!(view.read(cx).state().global_search_has_code_only);
        let code_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(code_hits.len(), 2);

        // Navigate down to second code hit and press Enter to jump to that conversation
        let expected_conv = code_hits[1].conversation_id;
        let expected_msg = code_hits[1].message_id;
        window.press("down", cx);
        assert_eq!(view.read(cx).state().global_search_selected, 1);
        window.press("enter", cx);

        assert!(!view.read(cx).state().global_search_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert_eq!(
            view.read(cx).state().highlighted_message_id,
            Some(expected_msg)
        );

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == expected_conv
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn in_chat_find_bar_match_counting_and_next_prev_navigation(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().in_chat_find_open);

        // Open In-Chat Find via Cmd/Ctrl-F
        window.press(&mod_shortcut("f"), cx);
        assert!(view.read(cx).state().in_chat_find_open);
        assert!(window.try_find("shale-in-chat-find").is_some());

        // Enter query matching multiple messages in the active thread
        let find_input = view.read(cx).in_chat_find_input().clone();
        find_input.update(cx, |s, cx| {
            s.set_value("GPUI", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);

        let total = view.read(cx).state().in_chat_find_matches.len();
        assert!(total >= 2, "expected >= 2 matches for 'GPUI', got {total}");
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("1 / {total}").as_str())
        );
        let first_highlight = view.read(cx).state().highlighted_message_id;
        assert!(first_highlight.is_some());

        // Next match advances counter and moves highlight + scroller target
        window.click("in-chat-find-next", cx);
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("2 / {total}").as_str())
        );
        let second_highlight = view.read(cx).state().highlighted_message_id;
        assert_ne!(first_highlight, second_highlight);

        // Prev match returns to match 1
        window.click("in-chat-find-prev", cx);
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("1 / {total}").as_str())
        );
        assert_eq!(
            view.read(cx).state().highlighted_message_id,
            first_highlight
        );

        // Escape dismisses In-Chat Find cleanly
        window.press("escape", cx);
        assert!(!view.read(cx).state().in_chat_find_open);
        assert!(window.try_find("shale-in-chat-find").is_none());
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
fn toast_notification_stack_displays_core_events_caps_at_three_and_dismisses(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-toast-stack").is_none());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Sync".into(),
                    message: "Indexed 12 threads".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Rate limit".into(),
                    message: "Retrying in 2s".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Success,
                    title: "Key saved".into(),
                    message: "Stored in OS keychain".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title: "Stream failed".into(),
                    message: "Upstream HTTP 503".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Bounded to max 3 visible; oldest ("Sync") evicted
        assert_eq!(view.read(cx).state().notifications.len(), 3);
        assert!(window.try_find("shale-toast-stack").is_some());
        assert!(window.try_find("shale-toast-0").is_some());
        assert!(window.try_find("shale-toast-1").is_some());
        assert!(window.try_find("shale-toast-2").is_some());
        assert!(window.try_find("shale-toast-3").is_none());
        assert_eq!(view.read(cx).state().notifications[1].title, "Key saved");
        assert_eq!(
            view.read(cx).state().notifications[2].title,
            "Stream failed"
        );

        // Dismiss each toast cleanly via its Close button
        window.click("toast-dismiss-0", cx);
        assert_eq!(view.read(cx).state().notifications.len(), 2);
        window.click("toast-dismiss-0", cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        window.click("toast-dismiss-0", cx);
        assert!(view.read(cx).state().notifications.is_empty());
        assert!(window.try_find("shale-toast-stack").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_tab_switching_and_masked_api_key_save_clears_plaintext(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("mode-settings", cx);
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

#[gpui_kit::test]
fn invalid_zed_theme_json_emits_error_toast_without_corrupting_theme(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("mode-settings", cx);
        window.click("settings-nav-Appearance", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);

        let prev_bg = cx.theme().background;
        let prev_name = view.read(cx).state().active_theme_name.clone();
        let prev_dark = view.read(cx).state().is_dark;

        // Populate invalid JSON and click Apply
        let zed_input = view.read(cx).zed_theme_input().clone();
        zed_input.update(cx, |s, cx| {
            s.set_value("{ broken zed theme json !!!", window, cx);
        });
        window.render_frame(cx);

        window.click("apply-zed-theme-btn", cx);

        // Active theme must remain completely intact and an Error toast must appear
        assert_eq!(cx.theme().background, prev_bg);
        assert_eq!(view.read(cx).state().active_theme_name, prev_name);
        assert_eq!(view.read(cx).state().is_dark, prev_dark);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|t| t.level == NotificationLevel::Error && t.title == "Invalid Zed theme")
        );
        assert!(window.try_find("shale-toast-stack").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_live_token_estimate_updates_on_typing_and_attachment_removal(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Demo showcase has 1 attachment (14,540 bytes -> 3,635 tokens)
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        let initial_label = window
            .find("composer-token-estimate")
            .label()
            .expect("token estimate visible")
            .to_owned();
        assert_eq!(initial_label, "~3,635 tok");

        // Typing updates the live token count dynamically
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value(
                "Explain how GPUI virtualized SumTree layout works in detail.",
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let typed_label = window
            .find("composer-token-estimate")
            .label()
            .expect("updated token estimate")
            .to_owned();
        assert_ne!(typed_label, initial_label);

        // Removing the attachment chip cleans up the attachment and recalculates tokens
        window.click("remove-att-0", cx);
        assert!(view.read(cx).state().composer_attachments.is_empty());
        let after_remove_label = window
            .find("composer-token-estimate")
            .label()
            .expect("draft-only token estimate")
            .to_owned();
        assert_eq!(after_remove_label, "~15 tok");
    })
    .unwrap();
}

#[gpui_kit::test]
fn ten_thousand_message_layout_and_scroll_stress_latency(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let jump_targets = [0usize, 1_234, 5_000, 7_777, 9_999, 2_500, 8_888, 42, 9_500, 0];
        let mut step_ms = Vec::with_capacity(jump_targets.len());

        for &target in &jump_targets {
            let start = Instant::now();
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(target, cx));
            });
            window.render_frame(cx);
            step_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            let top_ix = scroller.read(cx).logical_scroll_top().item_ix;
            if target >= 9_990 {
                assert!(
                    (9_985..=9_999).contains(&top_ix),
                    "expected tail viewport top near {target}, got {top_ix}"
                );
            } else {
                assert_eq!(top_ix, target);
            }
        }

        // Verify tail follow still works cleanly at 10k rows
        let tail_start = Instant::now();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        step_ms.push(tail_start.elapsed().as_secs_f64() * 1000.0);
        assert!(scroller.read(cx).is_following_tail());

        step_ms.sort_by(|a, b| a.total_cmp(b));
        let p50_ms = step_ms[step_ms.len() / 2];
        #[cfg(debug_assertions)]
        let max_p50_ms = 2_500.0;
        #[cfg(not(debug_assertions))]
        let max_p50_ms = 50.0;
        assert!(
            p50_ms < max_p50_ms,
            "10k message virtualized scroll layout p50 unexpectedly slow: {p50_ms:.2} ms (budget {max_p50_ms:.1} ms, samples: {step_ms:?})"
        );
    })
    .unwrap();
}
