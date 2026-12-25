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
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::StartConversation { content, .. }
        if content == "Compare B-trees and LSM trees"
    )));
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
                    AppCommand::PromoteQuickAsk { .. } | AppCommand::StartConversation { .. }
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
        // Text that was still held back when Stop was pressed arrives afterwards.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: 1,
                    text_delta: " </thi".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        assert_eq!(
            view.read(cx).state().quick_ask.response,
            "`Send` allows ownership transfer across threads. </thi"
        );
        assert!(!view.read(cx).state().quick_ask.is_streaming);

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
                    pricing: None,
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
                    pricing: None,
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
                cmds.iter().any(|c| matches!(
                    c,
                    AppCommand::StartConversation { content, .. } if content == "Question B"
                )),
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
                    pricing: None,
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
                    error_kind: None,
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
                    .any(|c| matches!(c, AppCommand::StartConversation { .. })),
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
                    .any(|c| matches!(c, AppCommand::StartConversation { .. })),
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
            pricing: None,
            status: MessageStatus::Cancelled,
        },
        CoreEvent::QuickAskDelta {
            window_id: window_b,
            request_id: request_b,
            text_delta: "Answer for B".into(),
            reasoning_delta: None,
        },
        // Late events for A must not reach B either.
        CoreEvent::QuickAskTextWasReasoning {
            window_id: window_a,
            request_id: request_a,
        },
        CoreEvent::QuickAskError {
            window_id: window_a,
            request_id: request_a,
            error: "error for A".into(),
            error_kind: None,
        },
        CoreEvent::QuickAskCompleted {
            window_id: window_b,
            request_id: request_b,
            usage: None,
            latency: None,
            pricing: None,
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
        archived: false,
        tags: Vec::new(),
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
            .any(|c| matches!(c, AppCommand::StartConversation { .. })),
        "the shortcut must not also send the answered question again in a new conversation"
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
        archived: false,
        tags: Vec::new(),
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

/// Counts the `(RunQuickAsk, StartConversation, PromoteQuickAsk)` commands emitted by one press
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
        count(|c| matches!(c, AppCommand::StartConversation { .. })),
        count(|c| matches!(c, AppCommand::PromoteQuickAsk { .. })),
    )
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
            // The standalone window saves the exchange itself.
            (
                mod_enter.as_str(),
                if standalone { (0, 0, 1) } else { (0, 1, 0) },
            ),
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
                    pricing: None,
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
fn long_quick_ask_markdown_reply() -> String {
    let mut out = String::from(
        "## SQLite WAL & Checkpoint Walkthrough\n\n\
         Below is a comprehensive breakdown covering write-ahead logging, reader snapshots, \
         and checkpoint starvation.\n\n",
    );
    for i in 1..=45 {
        out.push_str(&format!(
            "{i}. WAL frame {i}: readers pin a consistent snapshot while writers append sequentially.\n"
        ));
    }
    out.push_str("\n```rust\n");
    for i in 1..=35 {
        out.push_str(&format!(
            "fn wal_frame_{i:02}(page: u32, salt: u64) -> u64 {{ (page as u64).wrapping_mul({i}) ^ salt }}\n"
        ));
    }
    out.push_str("```\n\n");
    out.push_str(
        "| Mode | Blocks Readers | Truncates WAL | Notes |\n\
         | --- | --- | --- | --- |\n",
    );
    for i in 1..=25 {
        out.push_str(&format!(
            "| checkpoint_{i:02} | No | Optional | Verified row {i} in long table |\n"
        ));
    }
    out.push_str(
        "\nFinal summary line: all 100+ lines including code block and table must scroll cleanly \
         above the Quick Ask footer.\n",
    );
    out
}

fn mount_standalone_quick_ask(
    cx: &mut TestAppContext,
    vw: f32,
    vh: f32,
    mut state: shale_ui::ShaleUiState,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();

    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });

    let mut content = None;
    let handle = cx.open_window(size(px(vw), px(vh)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::quick_ask_window(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("standalone quick ask root view constructed");
    (handle, view, captured)
}

fn assert_quick_ask_chrome_and_footer_in_bounds(
    window: &gpui_kit::Window,
    vw: f32,
    vh: f32,
    expect_streaming: bool,
    context: &str,
) {
    let card = window.find("shale-quick-ask-card").bounds();
    let header = window.find("quick-ask-header").bounds();
    let answer = window.find("quick-ask-answer-pane").bounds();
    let footer = window.find("quick-ask-footer").bounds();
    let promote = window.find("quick-ask-promote").bounds();
    // The standalone window never draws Arena, so it must not offer the Arena action.
    let standalone = window.try_find("shale-standalone-quick-ask").is_some();
    assert_eq!(
        window.try_find("quick-ask-arena").is_none(),
        standalone,
        "{context}: Open in Arena must be offered only by the in-window overlay"
    );
    let mut footer_actions = vec![("quick-ask-promote", promote)];
    if !standalone {
        footer_actions.push(("quick-ask-arena", window.find("quick-ask-arena").bounds()));
    }

    let card_top: f32 = card.top().into();
    let card_bottom: f32 = card.bottom().into();
    let card_right: f32 = card.right().into();
    let header_top: f32 = header.top().into();
    let header_bottom: f32 = header.bottom().into();
    let answer_top: f32 = answer.top().into();
    let answer_bottom: f32 = answer.bottom().into();
    let footer_top: f32 = footer.top().into();
    let footer_bottom: f32 = footer.bottom().into();
    let footer_left: f32 = footer.left().into();
    let footer_right: f32 = footer.right().into();

    assert!(
        card_top >= 0.0 && card_bottom <= vh + 0.5 && card_right <= vw + 0.5,
        "{context}: card [{card_top}..{card_bottom}] right={card_right} must stay inside {vw}x{vh}"
    );
    assert!(
        header_top >= 0.0 && header_bottom <= vh + 0.5 && (header_bottom - header_top) >= 54.0,
        "{context}: header [{header_top}..{header_bottom}] must preserve full height inside {vw}x{vh}"
    );
    assert!(
        answer_top >= header_bottom - 1.0 && answer_bottom <= footer_top + 1.0,
        "{context}: answer pane [{answer_top}..{answer_bottom}] must stay between header ({header_bottom}) and footer ({footer_top})"
    );
    assert!(
        footer_top >= 0.0
            && footer_bottom <= vh + 0.5
            && (footer_bottom - footer_top) >= 34.0
            && footer_right <= vw + 0.5,
        "{context}: footer [{footer_top}..{footer_bottom}] right={footer_right} must remain visible inside {vw}x{vh}"
    );

    for (name, bounds) in footer_actions {
        let l: f32 = bounds.left().into();
        let r: f32 = bounds.right().into();
        let t: f32 = bounds.top().into();
        let b: f32 = bounds.bottom().into();
        assert!(
            l >= footer_left - 0.5
                && r <= footer_right + 0.5
                && r <= vw + 0.5
                && t >= footer_top - 0.5
                && b <= footer_bottom + 0.5
                && b <= vh + 0.5
                && (r - l) >= 24.0
                && (b - t) >= 16.0,
            "{context}: {name} [{l}..{r}, {t}..{b}] clipped outside footer [{footer_left}..{footer_right}, {footer_top}..{footer_bottom}] / viewport {vw}x{vh}"
        );
    }

    if expect_streaming {
        let stop = window.find("quick-ask-stop").bounds();
        let l: f32 = stop.left().into();
        let r: f32 = stop.right().into();
        let t: f32 = stop.top().into();
        let b: f32 = stop.bottom().into();
        assert!(
            l >= footer_left - 0.5
                && r <= footer_right + 0.5
                && b <= footer_bottom + 0.5
                && b <= vh + 0.5
                && (r - l) >= 24.0,
            "{context}: quick-ask-stop [{l}..{r}, {t}..{b}] clipped outside footer / viewport {vw}x{vh}"
        );
    }
}

#[gpui_kit::test]
fn standalone_quick_ask_long_reply_keeps_footer_in_bounds_and_scrolls_to_end(
    cx: &mut TestAppContext,
) {
    let long_reply = long_quick_ask_markdown_reply();

    for (vw, vh) in [(520.0_f32, 300.0_f32), (680.0, 420.0), (900.0, 650.0)] {
        let (handle, view, _commands) =
            mount_standalone_quick_ask(cx, vw, vh, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        let label = format!("standalone {vw}x{vh}");

        // 1. Submit query via Enter and flush any input events before streaming deltas.
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("Explain SQLite WAL checkpoints in detail", window, cx);
                s.focus(window, cx);
            });
            window.render_frame(cx);
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // 2. Stream a long 100+ line reply with code block and table.
        let req_id = cx
            .update_window(win, |_, window, cx| {
                let req_id = view
                    .read(cx)
                    .state()
                    .quick_ask
                    .active_request_id
                    .expect("Quick Ask stream must be active after Enter");
                view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::QuickAskDelta {
                            window_id: v.state().window_id,
                            request_id: req_id,
                            text_delta: long_reply.clone(),
                            reasoning_delta: None,
                        },
                        window,
                        cx,
                    );
                });
                window.render_frame(cx);
                req_id
            })
            .unwrap();
        // Let TextView::markdown finish background parsing & syntax highlighting.
        cx.run_until_parked();

        // 3. Verify mid-stream bounds with the fully laid-out 100+ line reply, then complete stream.
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                true,
                &format!("{label} mid-stream"),
            );

            let answer_bottom: f32 = window.find("quick-ask-answer-pane").bounds().bottom().into();
            let body_bottom: f32 = window
                .find("quick-ask-answer-body")
                .bounds()
                .bottom()
                .into();
            assert!(
                body_bottom > answer_bottom + 40.0,
                "{label} mid-stream: expected parsed long reply body bottom ({body_bottom}) to overflow answer pane bottom ({answer_bottom})"
            );

            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::QuickAskCompleted {
window_id: v.state().window_id,
                        request_id: req_id,
                        usage: None,
                        latency: Some(ResponseLatency::from_metrics(55, 640, 120)),
                        pricing: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        // 4. Verify completed bounds, scroll to the very end, and test model picker coexistence.
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                false,
                &format!("{label} completed"),
            );

            // The 100+ line reply must genuinely overflow the bounded answer viewport,
            // and scrolling down must bring the very bottom of the answer inside view
            // without moving or clipping the footer.
            let answer_bounds = window.find("quick-ask-answer-pane").bounds();
            let answer_bottom: f32 = answer_bounds.bottom().into();
            let body_bottom_before: f32 = window
                .find("quick-ask-answer-body")
                .bounds()
                .bottom()
                .into();
            assert!(
                body_bottom_before > answer_bottom + 40.0,
                "{label}: expected long reply body bottom ({body_bottom_before}) to overflow answer pane bottom ({answer_bottom})"
            );

            for _ in 0..24 {
                window.scroll(
                    "quick-ask-answer-pane",
                    gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-800.))),
                    cx,
                );
            }
            window.render_frame(cx);

            let body_bottom_after: f32 = window
                .find("quick-ask-answer-body")
                .bounds()
                .bottom()
                .into();
            assert!(
                body_bottom_after < body_bottom_before - 100.0,
                "{label}: answer scroll did not move content (before={body_bottom_before}, after={body_bottom_after})"
            );
            assert!(
                body_bottom_after <= answer_bottom + 2.0,
                "{label}: scrolling to end must reveal the last line inside answer pane (body_bottom={body_bottom_after}, answer_bottom={answer_bottom})"
            );
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                false,
                &format!("{label} after scrolling to end"),
            );

            // Even with the model picker open alongside the long reply, the footer must remain visible.
            window.click("quick-ask-model-chip", cx);
            window.render_frame(cx);
            assert!(window.try_find("quick-ask-model-picker").is_some());
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                false,
                &format!("{label} with model picker open"),
            );
            window.click("quick-ask-model-chip", cx);
            window.render_frame(cx);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn standalone_quick_ask_footer_actions_work_by_mouse_and_keyboard_across_viewports(
    cx: &mut TestAppContext,
) {
    let long_reply = long_quick_ask_markdown_reply();

    for (vw, vh) in [(520.0_f32, 300.0_f32), (680.0, 420.0), (900.0, 650.0)] {
        let label = format!("actions {vw}x{vh}");

        // (1) Mouse Stop while streaming + Keyboard Stop + the Arena shortcut keeps the answer
        let (handle, view, commands) =
            mount_standalone_quick_ask(cx, vw, vh, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("Compare WAL and rollback journal", window, cx);
                s.focus(window, cx);
            });
            window.render_frame(cx);
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let first_req_id = cx
            .update_window(win, |_, window, cx| {
                let req_id = view
                    .read(cx)
                    .state()
                    .quick_ask
                    .active_request_id
                    .expect("active request");
                view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::QuickAskDelta {
                            window_id: v.state().window_id,
                            request_id: req_id,
                            text_delta: long_reply.clone(),
                            reasoning_delta: None,
                        },
                        window,
                        cx,
                    );
                });
                window.render_frame(cx);
                req_id
            })
            .unwrap();
        cx.run_until_parked();

        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(window, vw, vh, true, &label);

            // Mouse click Stop cancels stream.
            window.click("quick-ask-stop", cx);
            window.render_frame(cx);
            assert!(
                !view.read(cx).state().quick_ask.is_streaming,
                "{label}: clicking Stop must cancel streaming"
            );

            // Re-stream and cancel via keyboard StopGeneration (Cmd/Ctrl+.).
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| s.focus(window, cx));
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert!(view.read(cx).state().quick_ask.is_streaming);
            window.press(&mod_shortcut("."), cx);
            window.render_frame(cx);
            assert!(
                !view.read(cx).state().quick_ask.is_streaming,
                "{label}: StopGeneration shortcut must cancel streaming"
            );

            // Start another stream to check that a completed answer survives the Arena shortcut.
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| s.focus(window, cx));
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(win, |_, window, cx| {
            let req_id = view
                .read(cx)
                .state()
                .quick_ask
                .active_request_id
                .expect("active request for arena shortcut check");
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::QuickAskDelta {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        text_delta: long_reply.clone(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::QuickAskCompleted {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        usage: None,
                        latency: None,
                        pricing: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(window, vw, vh, false, &label);
            let answer_body_before = window.find("quick-ask-answer-body").bounds();

            // Arena is never drawn in this window, so its shortcut must leave the
            // rendered answer and the input focus alone.
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| s.focus(window, cx));
            window.render_frame(cx);
            window.press(&mod_shortcut("shift-a"), cx);
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                false,
                &format!("{label} after Arena shortcut"),
            );
            assert_eq!(
                window.find("quick-ask-answer-body").bounds(),
                answer_body_before,
                "{label}: the full answer must still be rendered after Cmd/Ctrl+Shift+A"
            );
            assert!(window.try_find("shale-arena-view").is_none());
            assert_eq!(view.read(cx).state().quick_ask.response, long_reply);
            assert!(
                qa_input.read(cx).focus_handle(cx).is_focused(window),
                "{label}: focus must stay on the rendered Quick Ask input"
            );
        })
        .unwrap();
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::CancelQuickAsk { request_id: Some(id), .. } if *id == first_req_id)),
            "{label}: expected CancelQuickAsk for request {first_req_id}"
        );

        // (2) Mouse click "Open in full chat" with long completed reply.
        let (handle, view, commands) =
            mount_standalone_quick_ask(cx, vw, vh, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("Promote via mouse", window, cx);
                s.focus(window, cx);
            });
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            let req_id = view
                .read(cx)
                .state()
                .quick_ask
                .active_request_id
                .expect("active request for mouse promote");
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::QuickAskDelta {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        text_delta: long_reply.clone(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::QuickAskCompleted {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        usage: None,
                        latency: None,
                        pricing: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(window, vw, vh, false, &label);
            window.click("quick-ask-promote", cx);
        })
        .unwrap();
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::PromoteQuickAsk { prompt, response, .. }
                if prompt == "Promote via mouse" && response.contains("Final summary line")
            )),
            "{label}: mouse click Open in full chat must emit PromoteQuickAsk with full long reply"
        );

        // (3) Keyboard Cmd/Ctrl+Enter with long completed reply.
        let (handle, view, commands) =
            mount_standalone_quick_ask(cx, vw, vh, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let qa_input = view.read(cx).quick_ask_input().clone();
            qa_input.update(cx, |s, cx| {
                s.set_value("Promote via keyboard", window, cx);
                s.focus(window, cx);
            });
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            let req_id = view
                .read(cx)
                .state()
                .quick_ask
                .active_request_id
                .expect("active request for keyboard promote");
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::QuickAskDelta {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        text_delta: long_reply.clone(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::QuickAskCompleted {
                        window_id: v.state().window_id,
                        request_id: req_id,
                        usage: None,
                        latency: None,
                        pricing: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            window.press(&mod_shortcut("enter"), cx);
        })
        .unwrap();
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::PromoteQuickAsk { prompt, response, .. }
                if prompt == "Promote via keyboard" && response.contains("Final summary line")
            )),
            "{label}: Cmd/Ctrl+Enter must emit PromoteQuickAsk with full long reply"
        );
    }
}

#[gpui_kit::test]
fn standalone_quick_ask_runtime_resize_and_compact_overlay_preserve_footer_bounds(
    cx: &mut TestAppContext,
) {
    let long_reply = long_quick_ask_markdown_reply();

    // Runtime window resize across 900x650 -> 680x420 -> 520x300 -> 900x650.
    let (handle, view, _commands) =
        mount_standalone_quick_ask(cx, 900.0, 650.0, demo_showcase_state());
    let win: gpui_kit::AnyWindowHandle = handle.into();
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Resize stability check", window, cx);
            s.focus(window, cx);
        });
        window.press("enter", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(win, |_, window, cx| {
        let req_id = view
            .read(cx)
            .state()
            .quick_ask
            .active_request_id
            .expect("active request for resize check");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id: req_id,
                    text_delta: long_reply.clone(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id: v.state().window_id,
                    request_id: req_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert_quick_ask_chrome_and_footer_in_bounds(
            window,
            900.0,
            650.0,
            false,
            "initial 900x650",
        );
    })
    .unwrap();

    for (vw, vh) in [(680.0_f32, 420.0_f32), (520.0, 300.0), (900.0, 650.0)] {
        cx.simulate_window_resize(win, size(px(vw), px(vh)));
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_quick_ask_chrome_and_footer_in_bounds(
                window,
                vw,
                vh,
                false,
                &format!("resized to {vw}x{vh}"),
            );
        })
        .unwrap();
    }

    // Compact 900x600 main window overlay Quick Ask with long reply must also keep footer visible.
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let mut overlay_state = demo_showcase_state();
    overlay_state.quick_ask_open = true;
    overlay_state.quick_ask.prompt = "Overlay long reply".into();
    overlay_state.quick_ask.answered_prompt = Some("Overlay long reply".into());
    overlay_state.quick_ask.response = long_reply;
    overlay_state.quick_ask.response_status = Some(MessageStatus::Complete);

    let overlay_handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view =
            cx.new(|cx| ShaleRootView::with_state(overlay_state, Arc::new(|_| {}), window, cx));
        Root::new(view, window, cx)
    });
    let overlay_win: gpui_kit::AnyWindowHandle = overlay_handle.into();
    cx.update_window(overlay_win, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(overlay_win, |_, window, cx| {
        window.render_frame(cx);
        assert_quick_ask_chrome_and_footer_in_bounds(
            window,
            900.0,
            600.0,
            false,
            "overlay 900x600",
        );
    })
    .unwrap();
}

/// Asks `prompt` in a standalone window and streams `text` without finishing the reply.
fn stream_partial_standalone_answer(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    view: &Entity<ShaleRootView>,
    prompt: &str,
    text: &str,
) -> u64 {
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value(prompt, window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
    })
    .unwrap();
    // Let the Enter events settle, so that the request below is the one that stays active.
    cx.run_until_parked();
    cx.update_window(win, |_, window, cx| {
        let quick_ask = &view.read(cx).state().quick_ask;
        let request_id = quick_ask.active_request_id.expect("active request");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id: v.state().window_id,
                    request_id,
                    text_delta: text.into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        request_id
    })
    .unwrap()
}

/// The saved conversation id, response and status of the only promotion in `commands`.
fn only_promotion(
    commands: &Arc<Mutex<Vec<AppCommand>>>,
) -> (shale_core::ConversationId, String, Option<MessageStatus>) {
    let commands = commands.lock().unwrap();
    assert!(
        !commands
            .iter()
            .any(|c| matches!(c, AppCommand::StartConversation { .. })),
        "the standalone window closes, so it must not queue a send for itself"
    );
    let promotions: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::PromoteQuickAsk {
                conversation_id: Some(id),
                response,
                response_status,
                ..
            } => Some((*id, response.clone(), response_status.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(promotions.len(), 1);
    promotions[0].clone()
}

#[gpui_kit::test]
fn standalone_open_in_full_chat_keeps_unfinished_answers_with_their_status(
    cx: &mut TestAppContext,
) {
    const PARTIAL: &str = "WAL appends frames";
    // How the reply stood when "Open in full chat" was used, and the status to save.
    let error = MessageStatus::Error("upstream 502".into());
    let blocked = shale_core::StopReason::ContentFilter {
        provider_reason: "SAFETY".into(),
    };
    let cases = [
        ("stopped", PARTIAL, MessageStatus::Cancelled),
        ("mid-stream", PARTIAL, MessageStatus::Cancelled),
        ("thinking", "", MessageStatus::Cancelled),
        ("failed", PARTIAL, error),
        ("blocked", "", MessageStatus::EndedEarly(blocked)),
    ];
    for (label, text, expected) in cases {
        let (handle, view, commands) =
            mount_standalone_quick_ask(cx, 520.0, 300.0, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        let request_id = stream_partial_standalone_answer(cx, win, &view, "Explain WAL", text);
        cx.update_window(win, |_, window, cx| {
            match label {
                "stopped" => window.click("quick-ask-stop", cx),
                "failed" => view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::QuickAskError {
                            window_id: v.state().window_id,
                            request_id,
                            error: "upstream 502".into(),
                            error_kind: None,
                        },
                        window,
                        cx,
                    );
                }),
                "blocked" => view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::QuickAskCompleted {
                            window_id: v.state().window_id,
                            request_id,
                            usage: None,
                            latency: None,
                            pricing: None,
                            status: expected.clone(),
                        },
                        window,
                        cx,
                    );
                }),
                _ => {}
            }
            window.render_frame(cx);
            if label == "stopped" {
                window.click("quick-ask-promote", cx);
            } else {
                window.press(&mod_shortcut("enter"), cx);
            }
            // A second press while the save is running must not store the answer twice.
            window.press(&mod_shortcut("enter"), cx);
            window.render_frame(cx);
        })
        .unwrap();
        let (saved_id, response, status) = only_promotion(&commands);
        assert_eq!(response, text, "{label}");
        assert_eq!(status, Some(expected), "{label}");

        // The answer stays on screen until the engine has stored it, then the window closes.
        cx.update_window(win, |_, window, cx| {
            assert_eq!(view.read(cx).state().quick_ask.response, text, "{label}");
            let mut conversation = Conversation::new("Explain WAL");
            conversation.id = saved_id;
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(ConversationTree::new(conversation)),
                    },
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            cx.update_window(win, |_, _, _| {}).is_err(),
            "{label}: the window must close once the exchange is stored"
        );
    }
}

/// The only copy of an answer must not be cleared before its chat is stored.
#[gpui_kit::test]
fn answer_whose_chat_cannot_be_saved_comes_back_to_quick_ask(cx: &mut TestAppContext) {
    for saved in [true, false] {
        let mut state = demo_showcase_state();
        state.quick_ask.prompt = "Explain WAL".into();
        state.quick_ask.answered_prompt = Some("Explain WAL".into());
        state.quick_ask.response = "It is a log.".into();
        state.quick_ask.reasoning = Some("Compare rollback journal with WAL.".into());
        state.quick_ask.reasoning_expanded = Some(true);
        state.quick_ask.response_status = Some(MessageStatus::Complete);
        state.quick_ask.error = None;
        // Not what the window has selected now.
        let answered_by = shale_ui::AnswerSource {
            preset_id: None,
            model: shale_core::ModelBinding {
                provider_id: None,
                provider: ProviderKind::Ollama,
                model_id: "llama".into(),
                endpoint: Some(shale_core::EndpointClass::Local),
                scanned_url: None,
                chosen_by_user: true,
            },
            params: shale_core::ModelParams {
                system_prompt: Some("Be brief.".into()),
                local_only: true,
                ..Default::default()
            },
        };
        state.quick_ask.answered_by = Some(Box::new(answered_by.clone()));
        let price = shale_core::ReplyPricing::Unknown;
        state.quick_ask.pricing = Some(price);
        let (handle, view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("titlebar-quick-ask", cx);
            window.render_frame(cx);
            window.click("quick-ask-promote", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let (conversation_id, _, _) = only_promotion(&commands);
        assert!(cx.update(|cx| view.read(cx).state().quick_ask.response.is_empty()));
        assert!(cx.update(|cx| view.read(cx).state().quick_ask.reasoning.is_none()));

        let event = if saved {
            let mut conversation = Conversation::new("Explain WAL");
            conversation.id = conversation_id;
            CoreEvent::ConversationLoaded {
                tree: Box::new(ConversationTree::new(conversation)),
            }
        } else {
            CoreEvent::QuickAskPromotionFailed {
                conversation_id,
                error: "disk full".into(),
            }
        };
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.click("titlebar-quick-ask", cx);
            window.render_frame(cx);
            let quick_ask = &view.read(cx).state().quick_ask;
            let expected = if saved { "" } else { "It is a log." };
            let expected_reasoning = (!saved).then_some("Compare rollback journal with WAL.");
            assert_eq!(quick_ask.response, expected);
            assert_eq!(quick_ask.reasoning.as_deref(), expected_reasoning);
            assert_eq!(quick_ask.reasoning_expanded, (!saved).then_some(true));
            assert_eq!(quick_ask.has_promotable_answer_for("Explain WAL"), !saved);
            if saved {
                return;
            }
            // The second attempt saves the answer as what it is.
            commands.lock().unwrap().clear();
            window.click("quick-ask-promote", cx);
            let commands = commands.lock().unwrap();
            assert!(commands.iter().any(|c| matches!(
                c,
                AppCommand::PromoteQuickAsk {
                    reasoning,
                    model_id,
                    params,
                    pricing,
                    preset_id,
                    ..
                } if reasoning.as_deref() == Some("Compare rollback journal with WAL.")
                    && *model_id == answered_by.model.model_id
                    && *params == answered_by.params
                    && *pricing == Some(price)
                    && *preset_id == shale_core::ActivePreset::None
            )));
        })
        .unwrap();
    }
}

/// Reports to `view` that the only promotion in `commands` could not be stored.
fn fail_standalone_save(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    view: &Entity<ShaleRootView>,
    commands: &Arc<Mutex<Vec<AppCommand>>>,
) {
    let (conversation_id, _, _) = only_promotion(commands);
    cx.update_window(win, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskPromotionFailed {
                    conversation_id,
                    error: "disk full".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();
}

fn set_quick_ask_input(
    view: &Entity<ShaleRootView>,
    text: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    let input = view.read(cx).quick_ask_input().clone();
    input.update(cx, |s, cx| {
        s.set_value(text, window, cx);
        s.focus(window, cx);
    });
    window.render_frame(cx);
}

/// The question and unsent draft of the only promotion in `commands`.
fn promoted_question_and_draft(commands: &Arc<Mutex<Vec<AppCommand>>>) -> (String, Option<String>) {
    only_promotion(commands);
    commands
        .lock()
        .unwrap()
        .iter()
        .find_map(|c| match c {
            AppCommand::PromoteQuickAsk {
                prompt,
                unsent_draft,
                ..
            } => Some((prompt.clone(), unsent_draft.clone())),
            _ => None,
        })
        .unwrap()
}

#[gpui_kit::test]
fn standalone_open_in_full_chat_saves_the_answer_on_screen_and_drafts_newer_text(
    cx: &mut TestAppContext,
) {
    // Whether the reply has finished, and what the input holds when the button is used.
    let cases = [
        (false, "And checkpoints?", Some("And checkpoints?")),
        (true, "And checkpoints?", Some("And checkpoints?")),
        (false, "", None),
        (true, "Explain WAL", None),
    ];
    for (finished, typed, expected_draft) in cases {
        let label = format!("finished: {finished}, input: {typed:?}");
        let (handle, view, commands) =
            mount_standalone_quick_ask(cx, 520.0, 300.0, demo_showcase_state());
        let win: gpui_kit::AnyWindowHandle = handle.into();
        let request_id =
            stream_partial_standalone_answer(cx, win, &view, "Explain WAL", "WAL appends");
        cx.update_window(win, |_, window, cx| {
            set_quick_ask_input(&view, typed, window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            if finished {
                view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::QuickAskCompleted {
                            window_id: v.state().window_id,
                            request_id,
                            usage: None,
                            latency: None,
                            pricing: None,
                            status: MessageStatus::Complete,
                        },
                        window,
                        cx,
                    );
                });
                window.render_frame(cx);
            }
            window.click("quick-ask-promote", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (_, response, status) = only_promotion(&commands);
        assert_eq!(response, "WAL appends", "{label}");
        let expected_status = if finished {
            MessageStatus::Complete
        } else {
            MessageStatus::Cancelled
        };
        assert_eq!(status, Some(expected_status), "{label}");
        let (question, draft) = promoted_question_and_draft(&commands);
        assert_eq!(question, "Explain WAL", "{label}");
        assert_eq!(draft.as_deref(), expected_draft, "{label}");
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).state().quick_ask.response,
                "WAL appends",
                "{label}: the answer stays on screen until it is stored"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn standalone_save_ignores_unrelated_errors_and_keeps_the_answer_through_edits(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) =
        mount_standalone_quick_ask(cx, 520.0, 300.0, demo_showcase_state());
    let win: gpui_kit::AnyWindowHandle = handle.into();
    stream_partial_standalone_answer(cx, win, &view, "Explain WAL", "WAL appends");
    let runs = |commands: &Arc<Mutex<Vec<AppCommand>>>| {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::RunQuickAsk { .. }))
            .count()
    };
    let runs_before_save = runs(&commands);
    cx.update_window(win, |_, window, cx| {
        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
        // Another error does not end the save, so a second press must not store it again.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title: "Monthly Spend Cap Reached".into(),
                    message: "Raise the cap in Settings".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-error").is_none());
        window.press(&mod_shortcut("enter"), cx);

        // Keys are ignored during the save, and a changed input does not clear the answer.
        window.press("x", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).quick_ask_input().read(cx).value().as_ref(),
            "Explain WAL"
        );
        set_quick_ask_input(&view, "And checkpoints?", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        runs(&commands),
        runs_before_save,
        "Enter must not ask during the save"
    );
    fail_standalone_save(cx, win, &view, &commands);

    // The answer was not stored, so typing on must not clear it, and a retry saves it.
    cx.update_window(win, |_, window, cx| {
        set_quick_ask_input(&view, "And checkpoints in WAL?", window, cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-error").is_some());
        assert_eq!(view.read(cx).state().quick_ask.response, "WAL appends");
        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    let (retry_id, response, _) = only_promotion(&commands);
    assert_eq!(response, "WAL appends");
    assert_eq!(
        promoted_question_and_draft(&commands),
        (
            "Explain WAL".to_owned(),
            Some("And checkpoints in WAL?".to_owned())
        )
    );

    // An unrelated error does not keep the window open once the save is confirmed.
    cx.update_window(win, |_, window, cx| {
        let mut conversation = Conversation::new("Explain WAL");
        conversation.id = retry_id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title: "Unrelated".into(),
                    message: "Unrelated".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(ConversationTree::new(conversation)),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert!(cx.update_window(win, |_, _, _| {}).is_err());
}

#[gpui_kit::test]
fn overlay_open_in_full_chat_keeps_the_answer_and_moves_newer_text_to_the_composer(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    state.quick_ask_open = true;
    let (handle, view, commands) = mount_window(cx, state);
    let win: gpui_kit::AnyWindowHandle = handle.into();
    let request_id = stream_partial_standalone_answer(cx, win, &view, "Explain WAL", "WAL appends");
    cx.update_window(win, |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("Older draft", window, cx));
        set_quick_ask_input(&view, "And checkpoints?", window, cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id: v.state().window_id,
                    request_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.press(&mod_shortcut("enter"), cx);
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
    let (_, response, _) = only_promotion(&commands);
    assert_eq!(response, "WAL appends");
    // The new chat gets the newer text as its draft.
    assert_eq!(
        promoted_question_and_draft(&commands),
        (
            "Explain WAL".to_owned(),
            Some("And checkpoints?".to_owned())
        )
    );
    assert!(
        !commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::SendMessage { .. })),
        "the newer text is a draft and must not be sent"
    );
    cx.update_window(win, |_, _, cx| {
        assert_eq!(
            view.read(cx).composer_input().read(cx).value().as_ref(),
            "Older draft",
            "the draft of the chat on screen stays as it is"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn standalone_open_in_full_chat_survives_a_failed_save_and_hands_over_unasked_prompts(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) =
        mount_standalone_quick_ask(cx, 520.0, 300.0, demo_showcase_state());
    let win: gpui_kit::AnyWindowHandle = handle.into();
    stream_partial_standalone_answer(cx, win, &view, "Explain WAL", "WAL appends");
    cx.update_window(win, |_, window, cx| {
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    fail_standalone_save(cx, win, &view, &commands);
    cx.update_window(win, |_, window, cx| {
        assert!(window.try_find("quick-ask-error").is_some());
        assert_eq!(view.read(cx).state().quick_ask.response, "WAL appends");

        // Trying again saves the same answer with the same status.
        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    let (_, response, status) = only_promotion(&commands);
    assert_eq!(response, "WAL appends");
    assert_eq!(status, Some(MessageStatus::Cancelled));

    // Before anything was asked, the engine gets the question itself.
    let (handle, view, commands) =
        mount_standalone_quick_ask(cx, 520.0, 300.0, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Not asked yet", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    let (_, response, status) = only_promotion(&commands);
    assert!(response.is_empty());
    assert_eq!(status, None);
}

#[gpui_kit::test]
fn standalone_quick_ask_smallest_window_fits_key_banner_and_model_picker(cx: &mut TestAppContext) {
    let (vw, vh) = shale_ui::STANDALONE_QUICK_ASK_MIN_SIZE;
    for scale in [1.0_f32, 1.4] {
        for with_answer in [false, true] {
            let label = format!("{vw}x{vh} at {scale}, answer: {with_answer}");
            // The default state has no API key, so the banner is shown.
            let (handle, view, _) =
                mount_standalone_quick_ask(cx, vw, vh, shale_ui::ShaleUiState::default());
            let win: gpui_kit::AnyWindowHandle = handle.into();
            cx.update_window(win, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.set_ui_font_scale(scale, cx);
                    if with_answer {
                        v.state_mut().quick_ask.response = long_quick_ask_markdown_reply();
                        v.state_mut().quick_ask.response_status = Some(MessageStatus::Cancelled);
                    }
                    cx.notify();
                });
                window.render_frame(cx);
                window.click("quick-ask-model-chip", cx);
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(win, |_, window, cx| {
                window.render_frame(cx);
                let edges = |id: &'static str| {
                    let bounds = window.find(id).bounds();
                    (f32::from(bounds.top()), f32::from(bounds.bottom()))
                };
                let card = edges("shale-quick-ask-card");
                assert!(card.0 >= 0.0 && card.1 <= vh, "{label}: card {card:?}");

                // Every part is below the one before it and inside the card.
                let mut parts = vec![
                    "quick-ask-header",
                    "quick-ask-missing-key-warning",
                    "quick-ask-model-picker",
                ];
                if with_answer {
                    parts.push("quick-ask-answer-pane");
                }
                parts.push("quick-ask-footer");
                let mut previous_bottom = card.0;
                for id in parts {
                    let (top, bottom) = edges(id);
                    assert!(
                        top >= previous_bottom - 0.5 && bottom <= card.1 + 0.5,
                        "{label}: {id} [{top}..{bottom}] after {previous_bottom} in card {card:?}"
                    );
                    previous_bottom = bottom;
                }
                let footer = edges("quick-ask-footer");
                assert!(footer.1 - footer.0 >= 35.5, "{label}: footer {footer:?}");
                let promote = edges("quick-ask-promote");
                assert!(
                    promote.0 >= footer.0 && promote.1 <= footer.1,
                    "{label}: footer button {promote:?} in {footer:?}"
                );

                // Two whole model rows are readable without scrolling, and can be picked.
                let picker = edges("quick-ask-model-picker");
                let second_row = edges("quick-ask-model-option-1");
                assert!(
                    second_row.1 <= picker.1 && second_row.1 - second_row.0 >= 33.5,
                    "{label}: second row {second_row:?} in picker {picker:?}"
                );
                window.click("quick-ask-model-option-1", cx);
                assert!(!view.read(cx).state().quick_ask.model_picker_open);
            })
            .unwrap();
        }
    }
}

/// Issue #464: "Open in full chat" takes over what answered, even if the preset, the prompt and
/// the model were changed after the answer arrived.
#[gpui_kit::test]
fn a_promoted_quick_ask_answer_keeps_the_preset_prompt_and_model_that_wrote_it(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    let presets = state.presets.clone();
    state.apply_preset(&presets[0]);
    state.select_model(ProviderKind::Ollama, "answering-model");
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("Question", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        let (window_id, request_id, sent) = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::RunQuickAsk {
                    window_id,
                    request_id,
                    params,
                    ..
                } => Some((*window_id, *request_id, params.clone())),
                _ => None,
            })
            .expect("Quick Ask runs");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: "Answer".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id,
                    request_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
            v.state_mut().apply_preset(&presets[2]);
        });
        window.render_frame(cx);
        window.click("quick-ask-promote", cx);
        let commands = commands.lock().unwrap();
        let promoted = commands
            .iter()
            .find_map(|c| match c {
                AppCommand::PromoteQuickAsk {
                    model_id,
                    preset_id,
                    params,
                    ..
                } => Some((model_id.as_str(), *preset_id, params.clone())),
                _ => None,
            })
            .expect("the answer is promoted");
        assert_eq!(
            promoted,
            (
                "answering-model",
                shale_core::ActivePreset::Id(presets[0].id),
                sent
            )
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_streams_reasoning_toggles_disclosure_and_promotes_reasoning_and_provider_id(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.response.clear();

    // Add two OpenAI-compatible endpoints so promoting must keep the second instance ID.
    let mut compat_a = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat_a.display_name = "Compat A".into();
    compat_a.base_url = "http://127.0.0.1:9/v1".into();
    compat_a.enabled = true;
    let compat_a_id = compat_a.id;

    let mut compat_b = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat_b.display_name = "Compat B".into();
    compat_b.base_url = "http://127.0.0.1:10/v1".into();
    compat_b.enabled = true;
    let compat_b_id = compat_b.id;

    state.providers.push(compat_a);
    state.providers.push(compat_b);
    state.models_by_provider_id.insert(
        compat_a_id,
        vec![shale_core::ModelInfo {
            id: "reasoner-a".into(),
            display_name: "Reasoner A".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 64_000,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: false,
            supports_reasoning: true,
            supports_image_output: false,
            pricing: None,
        }],
    );
    state.models_by_provider_id.insert(
        compat_b_id,
        vec![shale_core::ModelInfo {
            id: "reasoner-b".into(),
            display_name: "Reasoner B".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 64_000,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: false,
            supports_reasoning: true,
            supports_image_output: false,
            pricing: None,
        }],
    );
    state.select_quick_ask_model(
        Some(compat_b_id),
        ProviderKind::OpenAiCompatible,
        "reasoner-b",
    );

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Compare WAL and rollback", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);

        let (window_id, request_id, run_provider_id) = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::RunQuickAsk {
                    window_id,
                    request_id,
                    provider_id,
                    ..
                } => Some((*window_id, *request_id, *provider_id)),
                _ => None,
            })
            .expect("RunQuickAsk emitted");
        assert_eq!(run_provider_id, Some(compat_b_id));

        // First reasoning delta arrives before any answer text: auto-expanded, no duplicate placeholder.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: String::new(),
                    reasoning_delta: Some("First, check WAL checkpoints. ".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-reasoning").is_some());
        assert!(window.try_find("quick-ask-reasoning-body").is_some());
        assert!(
            window.try_find("quick-ask-streaming-placeholder").is_none(),
            "streaming reasoning replaces the blank Thinking placeholder"
        );

        // User can collapse reasoning even while streaming continues.
        window.click("quick-ask-reasoning-toggle", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.reasoning_expanded,
            Some(false)
        );
        assert!(window.try_find("quick-ask-reasoning-body").is_none());

        // Second reasoning delta, answer delta, and completion with reasoning token count.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: "Readers never block writers.".into(),
                    reasoning_delta: Some("Second, compare readers.".into()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id,
                    request_id,
                    usage: Some(shale_core::TokenUsage {
                        input_tokens: 10,
                        output_tokens: 22,
                        cached_tokens: 0,
                        reasoning_tokens: 18,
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
        assert!(window.try_find("quick-ask-reasoning-body").is_none());
        assert!(
            window.try_find("quick-ask-reasoning-toggle").is_some(),
            "reasoning disclosure remains visible after completion"
        );

        // Re-expanding reveals the accumulated reasoning trace.
        window.click("quick-ask-reasoning-toggle", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.reasoning_expanded,
            Some(true)
        );
        assert!(window.try_find("quick-ask-reasoning-body").is_some());

        // Promoting preserves both reasoning and the exact provider instance ID.
        window.click("quick-ask-promote", cx);
        let commands = commands.lock().unwrap();
        let promoted = commands
            .iter()
            .find_map(|c| match c {
                AppCommand::PromoteQuickAsk {
                    prompt,
                    response,
                    reasoning,
                    provider_id,
                    ..
                } => Some((
                    prompt.clone(),
                    response.clone(),
                    reasoning.clone(),
                    *provider_id,
                )),
                _ => None,
            })
            .expect("PromoteQuickAsk emitted");
        assert_eq!(
            promoted,
            (
                "Compare WAL and rollback".into(),
                "Readers never block writers.".into(),
                Some("First, check WAL checkpoints. Second, compare readers.".into()),
                Some(compat_b_id),
            )
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_reasoning_collapses_by_default_when_answer_arrives_and_standalone_saves_reasoning(
    cx: &mut TestAppContext,
) {
    // 1. Default (untoggled) disclosure auto-expands during thinking and collapses once answer arrives.
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.response.clear();
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| {
            s.set_value("Explain Pin", window, cx);
            s.focus(window, cx);
        });
        window.press("enter", cx);
        window.render_frame(cx);
        let (window_id, request_id) = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::RunQuickAsk {
                    window_id,
                    request_id,
                    ..
                } => Some((*window_id, *request_id)),
                _ => None,
            })
            .expect("RunQuickAsk emitted");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: String::new(),
                    reasoning_delta: Some("Thinking about self-referential structs.".into()),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-reasoning-body").is_some());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: "Pin stops moves.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-reasoning-toggle").is_some());
        assert!(window.try_find("quick-ask-reasoning-body").is_none());
    })
    .unwrap();

    // 2. Standalone Quick Ask stopped mid-thinking saves reasoning even with no response text or API key.
    let mut standalone = demo_showcase_state();
    standalone.configured_keys.clear();
    standalone.configured_provider_ids.clear();
    let provider_id = standalone.providers.first().map(|p| p.id);
    standalone.quick_ask.provider_id = provider_id;
    let (s_handle, s_view, s_commands) = mount_standalone_quick_ask(cx, 520.0, 320.0, standalone);
    cx.update_window(s_handle.into(), |_, window, cx| {
        set_quick_ask_input(&s_view, "Think only", window, cx);
        s_view.update(cx, |v, cx| {
            let qa = &mut v.state_mut().quick_ask;
            qa.prompt = "Think only".into();
            qa.answered_prompt = Some("Think only".into());
            qa.response.clear();
            qa.reasoning = Some("Partial thinking before Stop.".into());
            qa.response_status = Some(MessageStatus::Cancelled);
            qa.provider_id = provider_id;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-reasoning-toggle").is_some());
        window.click("quick-ask-promote", cx);
        let cmds = s_commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::PromoteQuickAsk {
                prompt,
                response,
                reasoning,
                response_status,
                ..
            } if prompt == "Think only"
                && response.is_empty()
                && reasoning.as_deref() == Some("Partial thinking before Stop.")
                && *response_status == Some(MessageStatus::Cancelled)
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_esc_dismiss_and_undo_restore_reasoning_provider_and_metadata(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();

    let mut compat_b = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    compat_b.display_name = "Compat B".into();
    compat_b.base_url = "http://127.0.0.1:10/v1".into();
    compat_b.enabled = true;
    let compat_b_id = compat_b.id;
    state.providers.push(compat_b);
    state.models_by_provider_id.insert(
        compat_b_id,
        vec![shale_core::ModelInfo {
            id: "reasoner-b".into(),
            display_name: "Reasoner B".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            context_window: 64_000,
            max_output_tokens: 8_192,
            supports_vision: Some(false),
            supports_tools: false,
            supports_reasoning: true,
            supports_image_output: false,
            pricing: None,
        }],
    );
    state.select_quick_ask_model(
        Some(compat_b_id),
        ProviderKind::OpenAiCompatible,
        "reasoner-b",
    );

    let usage = shale_core::TokenUsage {
        input_tokens: 18,
        output_tokens: 44,
        cached_tokens: 0,
        reasoning_tokens: 21,
        ..shale_core::TokenUsage::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(48, 360, 72);
    let pricing = shale_core::ReplyPricing::Rates(shale_core::ModelPricing {
        input_per_million_usd: 2.0,
        output_per_million_usd: 8.0,
        cached_input_per_million_usd: None,
        cache_write_input_per_million_usd: None,
        long_context: None,
    });

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        set_quick_ask_input(&view, "Why use WAL mode?", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);

        let (window_id, request_id) = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::RunQuickAsk {
                    window_id,
                    request_id,
                    ..
                } => Some((*window_id, *request_id)),
                _ => None,
            })
            .expect("RunQuickAsk emitted");

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id,
                    text_delta: "Readers keep a consistent snapshot.".into(),
                    reasoning_delta: Some("Check MVCC snapshot isolation.".into()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id,
                    request_id,
                    usage: Some(usage),
                    latency: Some(latency),
                    pricing: Some(pricing),
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Dismiss via Esc archives the exchange instead of losing it.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert!(view.read(cx).state().quick_ask.response.is_empty());
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 1);

        // Reopen starts clean (no stale answer) while surfacing Undo & Recent affordances.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.response.is_empty());
        assert_eq!(view.read(cx).state().quick_ask.answered_prompt, None);
        assert!(window.try_find("quick-ask-undo-banner").is_some());
        assert!(window.try_find("quick-ask-history-toggle").is_some());

        // Clicking Undo restores prompt, answer, reasoning, provider_id, usage, latency, and pricing.
        window.click("quick-ask-undo", cx);
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-undo-banner").is_none());
        assert!(window.try_find("quick-ask-reasoning-toggle").is_some());
        assert_eq!(
            view.read(cx).quick_ask_input().read(cx).value().as_ref(),
            "Why use WAL mode?"
        );
        let qa = &view.read(cx).state().quick_ask;
        assert!(qa.history.is_empty());
        assert_eq!(qa.response, "Readers keep a consistent snapshot.");
        assert_eq!(
            qa.visible_reasoning(),
            Some("Check MVCC snapshot isolation.")
        );
        assert_eq!(qa.provider_id, Some(compat_b_id));
        assert_eq!(qa.usage, Some(usage));
        assert_eq!(qa.latency, Some(latency));
        assert_eq!(qa.pricing, Some(pricing));

        // Promoting the recalled answer preserves every metadata field.
        commands.lock().unwrap().clear();
        window.click("quick-ask-promote", cx);
        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::PromoteQuickAsk {
                prompt,
                response,
                reasoning,
                provider_id,
                usage: u,
                latency: l,
                pricing: p,
                ..
            } if prompt == "Why use WAL mode?"
                && response == "Readers keep a consistent snapshot."
                && reasoning.as_deref() == Some("Check MVCC snapshot isolation.")
                && *provider_id == Some(compat_b_id)
                && *u == Some(usage)
                && *l == Some(latency)
                && *p == Some(pricing)
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_backdrop_close_mode_switch_and_new_prompt_archive_and_keyboard_navigate(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    let window_id = state.window_id;
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);

        // 1. Complete Q1, then submit Q2 -> Q1 is archived cleanly.
        set_quick_ask_input(&view, "First question", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id: 1,
                    text_delta: "First answer".into(),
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
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        set_quick_ask_input(&view, "Second question", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 1);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "First question"
        );
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id: 2,
                    text_delta: "Partial second".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .unwrap();

    // 2. Dismiss Q2 mid-stream via backdrop click -> Q2 is archived as Cancelled with partial text.
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
    vcx.simulate_mouse_down(
        point(px(10.), px(10.)),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 2);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "Second question"
        );
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].response,
            "Partial second"
        );
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].response_status,
            Some(MessageStatus::Cancelled)
        );

        // 3. Reopen, start Q3, complete, then switch workspace mode -> close_quick_ask_state archives Q3.
        window.click("titlebar-quick-ask", cx);
        set_quick_ask_input(&view, "Third question", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id: 3,
                    text_delta: "Third answer".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::QuickAskCompleted {
                    window_id,
                    request_id: 3,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
            v.set_mode(AppMode::Arena, window, cx);
        });
        window.render_frame(cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 3);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "Third question"
        );

        // 4. Reopen, open Recent history drawer, test Esc closes drawer before card, then keyboard recall Q2.
        window.click("titlebar-quick-ask", cx);
        window.render_frame(cx);
        window.click("quick-ask-history-toggle", cx);
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-history-panel").is_some());
        assert!(window.try_find("quick-ask-history-item-0").is_some());
        assert!(window.try_find("quick-ask-history-item-1").is_some());
        assert!(window.try_find("quick-ask-history-item-2").is_some());

        // Esc closes only the history panel, keeping Quick Ask open.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(window.try_find("quick-ask-history-panel").is_none());

        // Reopen drawer, press Down -> highlights index 1 (Q2), Enter recalls Q2.
        window.click("quick-ask-history-toggle", cx);
        window.render_frame(cx);
        let qa_input = view.read(cx).quick_ask_input().clone();
        qa_input.update(cx, |s, cx| s.focus(window, cx));
        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.history_selected, 1);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-history-panel").is_none());
        assert_eq!(
            view.read(cx).state().quick_ask.answered_prompt.as_deref(),
            Some("Second question")
        );
        assert_eq!(view.read(cx).state().quick_ask.response, "Partial second");
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 2);

        // Dismiss Q2 with Esc, reopen with empty input, and press Up to undo.
        window.press("escape", cx);
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        qa_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("up", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().quick_ask.answered_prompt.as_deref(),
            Some("Second question")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_history_direct_promote_remove_clear_and_compact_layout(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let custom_pid = shale_core::ProviderId::new();
    let usage = shale_core::TokenUsage {
        input_tokens: 9,
        output_tokens: 21,
        cached_tokens: 0,
        reasoning_tokens: 5,
        ..shale_core::TokenUsage::default()
    };
    let latency = shale_core::ResponseLatency::from_metrics(25, 190, 55);
    let pricing = shale_core::ReplyPricing::Rates(shale_core::ModelPricing {
        input_per_million_usd: 1.2,
        output_per_million_usd: 4.8,
        cached_input_per_million_usd: None,
        cache_write_input_per_million_usd: None,
        long_context: None,
    });
    let window_id = state.window_id;
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    for (prompt, response, reasoning) in [
        ("Older prompt", "Older answer", Some("Older reasoning")),
        ("Newer prompt", "Newer answer", None),
    ] {
        state.quick_ask.answered_prompt = Some(prompt.into());
        state.quick_ask.response = response.into();
        state.quick_ask.reasoning = reasoning.map(str::to_owned);
        state.quick_ask.provider_id = Some(custom_pid);
        state.quick_ask.provider = ProviderKind::OpenAi;
        state.quick_ask.model_id = "gpt-4.1".into();
        state.quick_ask.usage = Some(usage);
        state.quick_ask.latency = Some(latency);
        state.quick_ask.pricing = Some(pricing);
        state.quick_ask.response_status = Some(MessageStatus::Complete);
        assert!(
            state
                .quick_ask
                .archive_and_clear_answer(window_id)
                .is_some()
        );
    }

    let (handle, view, commands) = mount_standalone_quick_ask(cx, 520.0, 320.0, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-undo-banner").is_some());
        let footer = window.find("quick-ask-footer").bounds();
        let footer_bottom: f32 = footer.bottom().into();
        assert!(footer_bottom <= 320.5, "undo banner must not clip footer");

        // Open history drawer at minimum standalone size (520x320) and ensure footer stays visible.
        window.click("quick-ask-history-toggle", cx);
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-history-panel").is_some());
        let footer = window.find("quick-ask-footer").bounds();
        let footer_bottom: f32 = footer.bottom().into();
        assert!(
            footer_bottom <= 320.5,
            "history drawer must not clip footer"
        );

        // Remove newest entry (#0) leaves only "Older prompt".
        window.click("quick-ask-history-remove-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 1);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "Older prompt"
        );

        // Directly promote the remaining history entry without losing reasoning/provider/pricing.
        commands.lock().unwrap().clear();
        window.click("quick-ask-history-promote-0", cx);
        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::PromoteQuickAsk {
                prompt,
                response,
                reasoning,
                provider_id,
                usage: u,
                latency: l,
                pricing: p,
                ..
            } if prompt == "Older prompt"
                && response == "Older answer"
                && reasoning.as_deref() == Some("Older reasoning")
                && *provider_id == Some(custom_pid)
                && *u == Some(usage)
                && *l == Some(latency)
                && *p == Some(pricing)
        )));
    })
    .unwrap();

    // Clear history button empties drawer and closes it.
    let mut clear_state = demo_showcase_state();
    clear_state.quick_ask.answered_prompt = Some("One item".into());
    clear_state.quick_ask.response = "One answer".into();
    clear_state.quick_ask.response_status = Some(MessageStatus::Complete);
    clear_state
        .quick_ask
        .archive_and_clear_answer(clear_state.window_id);
    clear_state.quick_ask_open = true;
    let (h2, v2, _) = mount_window(cx, clear_state);
    cx.update_window(h2.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("quick-ask-history-toggle", cx);
        window.render_frame(cx);
        assert!(window.try_find("quick-ask-history-panel").is_some());
        window.click("quick-ask-history-clear", cx);
        window.render_frame(cx);
        assert!(v2.read(cx).state().quick_ask.history.is_empty());
        assert!(window.try_find("quick-ask-history-panel").is_none());
        assert!(window.try_find("quick-ask-history-toggle").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_prompt_edit_and_arena_handoff_archive_previous_exchange(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.quick_ask.prompt.clear();
    state.quick_ask.clear_answer();
    let window_id = state.window_id;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        set_quick_ask_input(&view, "Original Q", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::QuickAskDelta {
                    window_id,
                    request_id: 1,
                    text_delta: "Original A".into(),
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
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Multiple keystrokes editing away archive Original Q/A only once.
        set_quick_ask_input(&view, "O", window, cx);
        window.render_frame(cx);
        set_quick_ask_input(&view, "Or", window, cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 1);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "Original Q"
        );
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].response,
            "Original A"
        );

        // Recall Original Q/A and hand off to Arena -> Original Q/A is re-archived cleanly.
        window.click("quick-ask-undo", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask.history.is_empty());
        assert_eq!(view.read(cx).state().quick_ask.response, "Original A");

        window.click("quick-ask-arena", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert_eq!(view.read(cx).state().quick_ask.history.len(), 1);
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].prompt,
            "Original Q"
        );
        assert_eq!(
            view.read(cx).state().quick_ask.history[0].response,
            "Original A"
        );
    })
    .unwrap();
}
