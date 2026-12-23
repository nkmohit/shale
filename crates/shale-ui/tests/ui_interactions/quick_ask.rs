use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn quick_ask_input_streaming_reply_promote_and_esc_dismiss(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(window.try_find("shale-quick-ask-card").is_some());

        // Update Quick Ask prompt and stream a live response chunk.
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("How does SQLite WAL mode work?", window, cx);
            s.focus(window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask.answered_prompt = Some("How does SQLite WAL mode work?".into());
            v.state_mut().quick_ask.is_streaming = true;
            v.state_mut().quick_ask.response = "WAL appends frames to `-wal` ".into();
            v.state_mut()
                .quick_ask
                .response
                .push_str("so readers never block writers.");
            v.state_mut().quick_ask.is_streaming = false;
            v.state_mut().quick_ask.response_status = Some(MessageStatus::Complete);
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.prompt,
            "How does SQLite WAL mode work?"
        );

        // Promote to full Chat emits PromoteQuickAsk and switches to Chat.
        window.click("quick-ask-promote", cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);

        // Re-open Quick Ask and dismiss via Escape key even while Input is focused.
        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);
        window.press("escape", cx);
        assert!(!view.read(cx).state().quick_ask_open);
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
fn quick_ask_arena_handoff_and_empty_enter_promote_transition_cleanly(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.quick_ask_open = true;
    state.quick_ask.prompt = "Compare B-trees and LSM trees".into();
    state.quick_ask.response.clear();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open in Arena transfers Quick Ask prompt into Arena composer (#29)
        window.click("quick-ask-arena", cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert_eq!(
            view.read(cx)
                .arena_composer_input()
                .read(cx)
                .value()
                .as_ref(),
            "Compare B-trees and LSM trees"
        );

        // Re-open Quick Ask with empty response and click Promote -> transitions to Chat & starts generation
        window.click("titlebar-quick-ask", cx);
        window.click("quick-ask-promote", cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(!view.read(cx).state().pending_sends.is_empty());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::CreateConversation { .. }))
    );
}

#[gpui_kit::test]
fn quick_ask_enter_streams_in_place_stop_and_esc_cancel_and_mod_enter_promotes(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.response.clear();
    state.quick_ask.latency = None;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open Quick Ask and enter a prompt.
        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);

        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Explain Rust Send and Sync", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);

        // 1) Enter streams in place without switching away from Quick Ask.
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(view.read(cx).state().quick_ask.is_streaming);
        assert_eq!(view.read(cx).state().quick_ask.active_request_id, Some(1));
        assert!(
            window.try_find("quick-ask-stop").is_some(),
            "Stop button must be visible while Quick Ask is streaming"
        );
        {
            let cmds = commands.lock().unwrap();
            assert!(cmds.iter().any(|c| matches!(
                c,
                AppCommand::RunQuickAsk {
                    request_id: 1,
                    prompt,
                    ..
                } if prompt == "Explain Rust Send and Sync"
            )));
            assert!(
                !cmds.iter().any(|c| matches!(
                    c,
                    AppCommand::PromoteQuickAsk { .. } | AppCommand::CreateConversation { .. }
                )),
                "plain Enter must stream in place rather than promoting to a full chat"
            );
        }

        // Apply streamed deltas (and verify stale request_id is ignored).
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 999,
                    text_delta: "STALE".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 1,
                    text_delta: "`Send` allows ownership transfer across threads.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.response,
            "`Send` allows ownership transfer across threads."
        );
        assert!(view.read(cx).state().quick_ask_open);

        // 2) Clicking Stop cancels the active stream cleanly while keeping Quick Ask open.
        window.click("quick-ask-stop", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(!view.read(cx).state().quick_ask.is_streaming);
        assert_eq!(view.read(cx).state().quick_ask.active_request_id, None);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::CancelQuickAsk {
                request_id: Some(1),
                ..
            }
        )));

        // 3) Re-submit with Enter, complete streaming, then Cmd/Ctrl-Enter promotes with answer.
        qa_input.update(cx, |s, cx| s.focus(window, cx));
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.active_request_id, Some(2));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 2,
                    text_delta: "Send moves across threads; Sync shares references.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id: v.state().window_id,
                    request_id: 2,
                    usage: None,
                    latency: Some(shale_core::ResponseLatency::from_metrics(42, 320, 48)),
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask.is_streaming);
        assert!(view.read(cx).state().quick_ask.latency.is_some());
        assert!(view.read(cx).state().quick_ask_open);

        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::PromoteQuickAsk { prompt, response, .. }
            if prompt == "Explain Rust Send and Sync"
                && response == "Send moves across threads; Sync shares references."
        )));

        // 4) Re-open Quick Ask, start streaming, and press Esc -> cancels stream and dismisses.
        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);
        qa_input.update(cx, |s, cx| s.focus(window, cx));
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.is_streaming);
        assert_eq!(view.read(cx).state().quick_ask.active_request_id, Some(3));

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(!view.read(cx).state().quick_ask.is_streaming);
        assert!(commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::CancelQuickAsk {
                request_id: Some(3),
                ..
            }
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_prevents_stale_answer_promotion_and_handles_error_and_mid_stream_promote(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // (a) Ask A -> complete -> edit prompt to B -> Cmd-Enter must NOT carry stale answer A.
        window.click("titlebar-quick-ask", cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Question A", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.answered_prompt.as_deref(),
            Some("Question A")
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 1,
                    text_delta: "Answer to A".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id: v.state().window_id,
                    request_id: 1,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.response, "Answer to A");

        // Edit prompt to B -> stale answer A is cleared and Cmd-Enter creates a fresh streaming chat.
        commands.lock().unwrap().clear();
        qa_input.update(cx, |s, cx| {
            s.set_value("Question B", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        assert!(
            view.read(cx).state().quick_ask.response.is_empty(),
            "editing prompt away from answered_prompt must clear stale response"
        );
        assert_eq!(view.read(cx).state().quick_ask.answered_prompt, None);

        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let cmds = commands.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
                "Cmd-Enter after editing prompt must NOT promote stale answer A"
            );
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, AppCommand::CreateConversation { .. })),
                "Cmd-Enter after editing prompt must create a new conversation to stream Question B"
            );
        }
        assert_eq!(
            view.read(cx)
                .state()
                .pending_sends
                .last()
                .map(|p| p.content.as_str()),
            Some("Question B")
        );

        // (b) Dismiss (Esc) -> reopen clears stale response / answered_prompt / error.
        window.click("titlebar-quick-ask", cx);
        qa_input.update(cx, |s, cx| {
            s.set_value("Question C", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 2,
                    text_delta: "Answer to C".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id: v.state().window_id,
                    request_id: 2,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.response, "Answer to C");

        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().quick_ask.response.is_empty(),
            "reopening Quick Ask after dismiss must not show stale response"
        );
        assert_eq!(view.read(cx).state().quick_ask.answered_prompt, None);
        assert_eq!(view.read(cx).state().quick_ask.error, None);

        // (c) Cmd-Enter after partial deltas + QuickAskError does NOT save as Complete
        //     and does NOT push a redundant error toast.
        let toasts_before_error = view.read(cx).state().notifications.len();
        qa_input.update(cx, |s, cx| {
            s.set_value("Question D", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 3,
                    text_delta: "Partial before crash".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskError {
                    window_id: v.state().window_id,
                    request_id: 3,
                    error: "upstream 502".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.error.as_deref(),
            Some("upstream 502")
        );
        assert_eq!(
            view.read(cx).state().notifications.len(),
            toasts_before_error,
            "Quick Ask inline error must not also spam an error toast"
        );

        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let cmds = commands.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
                "Cmd-Enter after QuickAskError must NOT save partial/errored text as Complete"
            );
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, AppCommand::CreateConversation { .. })),
                "Cmd-Enter after QuickAskError must stream fresh in a new conversation"
            );
        }

        // (d) Cmd-Enter mid-stream cancels Quick Ask and streams fresh in full chat.
        window.click("titlebar-quick-ask", cx);
        qa_input.update(cx, |s, cx| {
            s.set_value("Question E", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 4,
                    text_delta: "Halfway through".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.is_streaming);

        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert!(!view.read(cx).state().quick_ask.is_streaming);
        {
            let cmds = commands.lock().unwrap();
            assert!(
                cmds.iter().any(|c| matches!(
                    c,
                    AppCommand::CancelQuickAsk {
                        request_id: Some(4),
                        ..
                    }
                )),
                "Cmd-Enter mid-stream must cancel the active Quick Ask stream"
            );
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
                "Cmd-Enter mid-stream must NOT save truncated partial text as Complete"
            );
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, AppCommand::CreateConversation { .. })),
                "Cmd-Enter mid-stream must create a new conversation to stream fresh"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_in_two_windows_keeps_each_answer_in_its_own_window(cx: &mut TestAppContext) {
    // Mount both windows before typing: every mount registers the key bindings again, and
    // both windows must handle Enter the same way to end up with equal request ids.
    let windows = ["Question from A", "Question from B"].map(|prompt| {
        let mut state = demo_showcase_state();
        state.quick_ask.prompt.clear();
        state.quick_ask.clear_answer();
        (prompt, mount_window(cx, state))
    });
    let requests = windows
        .each_ref()
        .map(|(prompt, (handle, view, commands))| {
            cx.update_window((*handle).into(), |_, window, cx| {
                window.render_frame(cx);
                window.click("titlebar-quick-ask", cx);
                let qa_input = view.read(cx).quick_ask_input().clone();
                qa_input.update(cx, |s, cx| {
                    s.set_value(*prompt, window, cx);
                    s.focus(window, cx);
                });
                window.render_frame(cx);
                window.press("enter", cx);
            })
            .unwrap();
            // The newest request is the one that the window is waiting on.
            commands
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|c| match c {
                    AppCommand::RunQuickAsk {
                        window_id,
                        request_id,
                        ..
                    } => Some((*window_id, *request_id)),
                    _ => None,
                })
                .expect("submitting Quick Ask must emit RunQuickAsk")
        });

    let [(window_a, request_a), (window_b, request_b)] = requests;
    assert_ne!(window_a, window_b, "each window needs its own scope");
    assert_eq!(request_a, request_b, "windows count request ids separately");

    // The engine broadcasts every event to both windows.
    let events = [
        CoreEvent::QuickAskCompleted {
            window_id: window_a,
            request_id: request_a,
            usage: None,
            latency: None,
            status: MessageStatus::Cancelled,
        },
        CoreEvent::QuickAskDelta {
            window_id: window_b,
            request_id: request_b,
            text_delta: "Answer for B".into(),
            reasoning_delta: None,
        },
        // A late error for A must not reach B either.
        CoreEvent::QuickAskError {
            window_id: window_a,
            request_id: request_a,
            error: "error for A".into(),
        },
        CoreEvent::QuickAskCompleted {
            window_id: window_b,
            request_id: request_b,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        },
    ];
    for (_, (handle, view, _)) in &windows {
        cx.update_window((*handle).into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                for event in events.clone() {
                    v.apply_core_event(event, window, cx);
                }
            });
        })
        .unwrap();
    }

    cx.update(|cx| {
        let a = &windows[0].1.1.read(cx).state().quick_ask;
        assert_eq!(a.response, "");
        assert_eq!(a.response_status, Some(MessageStatus::Cancelled));
        let b = &windows[1].1.1.read(cx).state().quick_ask;
        assert_eq!(b.response, "Answer for B");
        assert_eq!(b.response_status, Some(MessageStatus::Complete));
        assert_eq!(b.error, None);
        assert!(!b.is_streaming);
    });
}

#[gpui_kit::test]
fn quick_ask_open_in_full_chat_switches_initiating_window_and_preserves_second_window(
    cx: &mut TestAppContext,
) {
    // Window 1 starts on a blank chat with `multi_window_scoped = true`, matching real app startup.
    let mut win1_state = demo_showcase_state();
    win1_state.multi_window_scoped = true;
    win1_state.accept_initial_conversation = false;
    win1_state.active_tree = None;
    win1_state.conversations.clear();
    win1_state.quick_ask.prompt.clear();
    win1_state.quick_ask.clear_answer();

    // Window 2 displays its own existing conversation and must never be hijacked.
    let mut win2_state = demo_showcase_state();
    win2_state.multi_window_scoped = true;
    win2_state.accept_initial_conversation = false;
    let win2_conv_id = win2_state
        .active_conversation_id()
        .expect("window 2 has initial active conversation");

    let (handle1, view1, commands1) = mount_window(cx, win1_state);
    let (handle2, view2, _commands2) = mount_window(cx, win2_state);

    // 1. From a blank chat in Window 1, complete Quick Ask and click "Open in full chat".
    let promoted_id_1 = cx
        .update_window(handle1.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("titlebar-quick-ask", cx);
            let qa_input = view1.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("How does SQLite WAL mode work?", window, cx);
                s.focus(window, cx);
            });
            view1.update(cx, |v, cx| {
                v.state_mut().quick_ask.answered_prompt =
                    Some("How does SQLite WAL mode work?".into());
                v.state_mut().quick_ask.response =
                    "WAL appends frames to a sidecar log so readers never block writers.".into();
                v.state_mut().quick_ask.is_streaming = false;
                v.state_mut().quick_ask.response_status = Some(MessageStatus::Complete);
                cx.notify();
            });
            window.render_frame(cx);

            commands1.lock().unwrap().clear();
            window.click("quick-ask-promote", cx);
            window.render_frame(cx);

            assert!(!view1.read(cx).state().quick_ask_open);
            assert_eq!(view1.read(cx).state().mode, AppMode::Chat);
            let promoted_id = commands1
                .lock()
                .unwrap()
                .iter()
                .find_map(|c| match c {
                    AppCommand::PromoteQuickAsk {
                        conversation_id: Some(id),
                        prompt,
                        response,
                        ..
                    } if prompt == "How does SQLite WAL mode work?"
                        && response.contains("readers never block writers") =>
                    {
                        Some(*id)
                    }
                    _ => None,
                })
                .expect("Open in full chat must emit PromoteQuickAsk with pre-allocated conversation_id");
            assert_eq!(
                view1.read(cx).state().pending_conversation_id,
                Some(promoted_id)
            );
            promoted_id
        })
        .unwrap();

    let mut conv1 = Conversation::new("How does SQLite WAL mode work?");
    conv1.id = promoted_id_1;
    let mut tree1 = ConversationTree::new(conv1);
    let u1 = tree1
        .insert_message(Message::user(
            promoted_id_1,
            None,
            "How does SQLite WAL mode work?",
        ))
        .unwrap();
    tree1
        .insert_message(Message::assistant(
            promoted_id_1,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "WAL appends frames to a sidecar log so readers never block writers.",
            MessageStatus::Complete,
        ))
        .unwrap();
    let summary1 = shale_core::ConversationSummary {
        id: promoted_id_1,
        title: "How does SQLite WAL mode work?".into(),
        folder_id: None,
        pinned: false,
        preset_id: None,
        created_at: tree1.conversation().created_at,
        updated_at: tree1.conversation().updated_at,
        message_count: 2,
        preview: Some("WAL appends frames to a sidecar log".into()),
    };

    // Broadcast the engine events to BOTH windows.
    cx.update_window(handle1.into(), |_, window, cx| {
        view1.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree1.clone()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: summary1.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let st = view1.read(cx).state();
        assert_eq!(st.active_conversation_id(), Some(promoted_id_1));
        assert_eq!(st.pending_conversation_id, None);
        assert_eq!(st.active_message_count(), 2);
        assert_eq!(
            st.active_tree.as_ref().unwrap().current_active_path()[1].content,
            "WAL appends frames to a sidecar log so readers never block writers."
        );
        assert!(st.conversations.iter().any(|c| c.id == promoted_id_1));
        assert!(window.try_find("sidebar-thread-0").is_some());
    })
    .unwrap();

    cx.update_window(handle2.into(), |_, window, cx| {
        view2.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree1),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated { summary: summary1 },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let st = view2.read(cx).state();
        assert_eq!(
            st.active_conversation_id(),
            Some(win2_conv_id),
            "second window must retain its own conversation when Window 1 opens Quick Ask in full chat"
        );
        assert!(st.conversations.iter().any(|c| c.id == promoted_id_1));
    })
    .unwrap();

    // 2. From a non-blank chat in Window 1 (now showing `promoted_id_1`), promote a second
    //    Quick Ask exchange via Cmd/Ctrl+Enter and confirm the visible thread switches.
    let promoted_id_2 = cx
        .update_window(handle1.into(), |_, window, cx| {
            window.click("titlebar-quick-ask", cx);
            let qa_input = view1.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("What is zero-copy parsing?", window, cx);
                s.focus(window, cx);
            });
            view1.update(cx, |v, cx| {
                v.state_mut().quick_ask.answered_prompt = Some("What is zero-copy parsing?".into());
                v.state_mut().quick_ask.response =
                    "Zero-copy parsing borrows slices directly from the input buffer.".into();
                v.state_mut().quick_ask.is_streaming = false;
                v.state_mut().quick_ask.response_status = Some(MessageStatus::Complete);
                cx.notify();
            });
            window.render_frame(cx);

            commands1.lock().unwrap().clear();
            window.press(&mod_shortcut("enter"), cx);
            window.render_frame(cx);

            commands1
                .lock()
                .unwrap()
                .iter()
                .find_map(|c| match c {
                    AppCommand::PromoteQuickAsk {
                        conversation_id: Some(id),
                        prompt,
                        ..
                    } if prompt == "What is zero-copy parsing?" => Some(*id),
                    _ => None,
                })
                .expect(
                    "Cmd/Ctrl+Enter must emit PromoteQuickAsk with pre-allocated conversation_id",
                )
        })
        .unwrap();
    assert_ne!(promoted_id_2, promoted_id_1);
    assert!(
        !commands1
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::CreateConversation { .. })),
        "one Cmd/Ctrl+Enter must not also create a second conversation"
    );

    let mut conv2 = Conversation::new("What is zero-copy parsing?");
    conv2.id = promoted_id_2;
    let mut tree2 = ConversationTree::new(conv2);
    let u2 = tree2
        .insert_message(Message::user(
            promoted_id_2,
            None,
            "What is zero-copy parsing?",
        ))
        .unwrap();
    tree2
        .insert_message(Message::assistant(
            promoted_id_2,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Zero-copy parsing borrows slices directly from the input buffer.",
            MessageStatus::Complete,
        ))
        .unwrap();
    let summary2 = shale_core::ConversationSummary {
        id: promoted_id_2,
        title: "What is zero-copy parsing?".into(),
        folder_id: None,
        pinned: false,
        preset_id: None,
        created_at: tree2.conversation().created_at,
        updated_at: tree2.conversation().updated_at,
        message_count: 2,
        preview: Some("Zero-copy parsing borrows slices".into()),
    };

    cx.update_window(handle1.into(), |_, window, cx| {
        view1.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree2.clone()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: summary2.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let st = view1.read(cx).state();
        assert_eq!(
            st.active_conversation_id(),
            Some(promoted_id_2),
            "second Quick Ask promotion must replace the old visible thread"
        );
        assert_eq!(st.pending_conversation_id, None);
        assert_eq!(st.active_message_count(), 2);
    })
    .unwrap();

    cx.update_window(handle2.into(), |_, window, cx| {
        view2.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree2),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated { summary: summary2 },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view2.read(cx).state().active_conversation_id(),
            Some(win2_conv_id),
            "second window must still retain its own selection"
        );
    })
    .unwrap();
}

/// Counts the `(RunQuickAsk, CreateConversation, PromoteQuickAsk)` commands emitted by one press
/// of `key`, after every deferred input event has been delivered.
fn commands_from_one_quick_ask_key_press(
    cx: &mut TestAppContext,
    standalone: bool,
    key: &str,
) -> (usize, usize, usize) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();

    let commands: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = commands.clone();
    let on_command: CommandCallback = Arc::new(move |command| sink.lock().unwrap().push(command));
    let mut content = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| {
            if standalone {
                ShaleRootView::quick_ask_window(state, on_command, window, cx)
            } else {
                ShaleRootView::with_state(state, on_command, window, cx)
            }
        });
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        if !standalone {
            window.click("titlebar-quick-ask", cx);
        }
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |input, cx| {
            input.set_value("Explain Rust Send and Sync", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    commands.lock().unwrap().clear();

    // The input reports Enter through an event that is only delivered once this update ends, so
    // counting inside it would miss a second submission.
    cx.update_window(handle.into(), |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();

    let commands = commands.lock().unwrap();
    let count = |matches: fn(&AppCommand) -> bool| commands.iter().filter(|c| matches(c)).count();
    (
        count(|c| matches!(c, AppCommand::RunQuickAsk { .. })),
        count(|c| matches!(c, AppCommand::CreateConversation { .. })),
        count(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
    )
}

#[gpui_kit::test]
fn enter_still_sends_in_the_standalone_window_after_open_in_arena(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    let commands: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = commands.clone();
    let on_command: CommandCallback = Arc::new(move |command| sink.lock().unwrap().push(command));
    let mut content = None;
    let handle = cx.open_window(size(px(720.), px(520.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::quick_ask_window(state, on_command, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("quick-ask-arena", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |input, cx| {
            input.set_value("Explain Rust Send and Sync", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let commands = commands.lock().unwrap();
    let runs = commands
        .iter()
        .filter(|c| matches!(c, AppCommand::RunQuickAsk { .. }))
        .count();
    assert_eq!(runs, 1);
}

#[gpui_kit::test]
fn one_quick_ask_key_press_sends_exactly_one_command(cx: &mut TestAppContext) {
    // Register key bindings once: registering them per window would repeat every input event.
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let mod_enter = mod_shortcut("enter");
    for standalone in [false, true] {
        for (key, expected) in [
            ("enter", (1, 0, 0)),
            ("shift-enter", (1, 0, 0)),
            (mod_enter.as_str(), (0, 1, 0)),
        ] {
            assert_eq!(
                commands_from_one_quick_ask_key_press(cx, standalone, key),
                expected,
                "{key} with standalone = {standalone}"
            );
        }
    }
}

#[gpui_kit::test]
fn quick_ask_stopped_by_safety_filter_shows_reason_and_is_not_promotable(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.quick_ask_open = true;
    state.quick_ask.clear_answer();
    state.quick_ask.answered_prompt = Some("Tell me".into());
    state.quick_ask.active_request_id = Some(1);
    let window_id = state.window_id;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id: 1,
                    text_delta: "Here is how".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id,
                    request_id: 1,
                    usage: None,
                    latency: None,
                    status: MessageStatus::EndedEarly(StopReason::ContentFilter {
                        provider_reason: "SAFETY".into(),
                    }),
                },
                window,
                cx,
            );
        });
        let quick_ask = &view.read(cx).state().quick_ask;
        assert_eq!(quick_ask.response, "Here is how");
        assert!(!quick_ask.has_promotable_answer_for("Tell me"));
        let first_model = quick_ask.model_id.clone();
        window.render_frame(cx);
        assert_eq!(
            window.find("quick-ask-ended-early").label(),
            Some("Stopped by the provider's safety filter (SAFETY)")
        );

        // Picking another model to try again keeps the partial answer, so the notice stays too.
        window.click("quick-ask-model-chip", cx);
        window.render_frame(cx);
        let other_model = view
            .read(cx)
            .state()
            .quick_ask_model_options()
            .iter()
            .position(|option| option.model_id != first_model)
            .expect("catalog should include another model");
        window.click(
            gpui_kit::SharedString::from(format!("quick-ask-model-option-{other_model}")),
            cx,
        );
        window.render_frame(cx);
        let quick_ask = &view.read(cx).state().quick_ask;
        assert_ne!(quick_ask.model_id, first_model);
        assert_eq!(quick_ask.response, "Here is how");
        assert_eq!(
            window.find("quick-ask-ended-early").label(),
            Some("Stopped by the provider's safety filter (SAFETY)")
        );
    })
    .unwrap();
}
