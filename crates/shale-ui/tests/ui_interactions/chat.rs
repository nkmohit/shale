use super::helpers::*;
use super::*;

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

#[gpui_kit::test]
fn empty_state_submit_avoids_phantom_conversation_id_and_flushes_on_load(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().active_tree.is_none());

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Explain Rust Pin<T> invariants", window, cx);
        });
        window.render_frame(cx);

        // Clicking Send with no persisted conversation emits CreateConversation (NOT phantom SendMessage)
        window.click("composer-send-btn", cx);
        let create_req_id = {
            let cmds = commands.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "must not emit SendMessage with an unpersisted phantom ConversationId"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::CreateConversation { request_id, .. } => *request_id,
                    _ => None,
                })
                .expect("CreateConversation must carry a correlation request_id")
        };

        // Once engine responds with correlated ConversationCreated containing real persisted ID, SendMessage flushes
        let persisted_conv = shale_core::Conversation::new("Explain Rust Pin<T> invariants");
        let persisted_id = persisted_conv.id;
        let persisted_tree = shale_core::ConversationTree::new(persisted_conv);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationCreated {
                    request_id: Some(create_req_id),
                    tree: Box::new(persisted_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendMessage { conversation_id, parent_id, content, .. }
            if *conversation_id == persisted_id && parent_id.is_none() && content.contains("Pin<T>")
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn native_math_display_and_mermaid_diagram_render_and_degrade_cleanly(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::demo_math_mermaid_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_item(0, cx));
        window.render_frame(cx);

        // Native LaTeX math cards and Mermaid diagram card render inside the rich message
        assert!(window.try_find("math-card-r1-b1").is_some());
        assert!(window.try_find("math-card-r1-b3").is_some());
        assert!(window.try_find("mermaid-card-r1-b5").is_some());

        // Malformed Mermaid & unclosed streaming math/mermaid blocks degrade cleanly with zero panics
        let conv_id = view
            .read(cx)
            .state()
            .active_tree
            .as_ref()
            .unwrap()
            .conversation()
            .id;
        let parent_id = view.read(cx).state().active_messages().last().map(|m| m.id);
        let malformed = shale_core::Message::assistant(
            conv_id,
            parent_id,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Malformed Mermaid:\n\n```mermaid\nnot_a_valid_diagram ???\n```\n\nUnclosed streaming math:\n\n$$\\frac{1}{x",
            MessageStatus::Streaming,
        );
        view.update(cx, |v, cx| {
            if let Some(tree) = &mut v.state_mut().active_tree {
                let _ = tree.insert_message(malformed);
            }
            let count = v.state().active_message_count();
            v.scroller().update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("mermaid-card-r2-b1").is_some());
        assert!(window.try_find("math-card-r2-b3").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn hover_revealed_message_actions_and_user_header_edit_branch(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        // Hovering the user turn card (row 2) reveals the header Edit & Copy actions cleanly
        window.hover(("msg-row", 2usize), cx);
        window.click(("msg-edit-branch", 2usize), cx);
        assert!(view.read(cx).state().editing_message_id.is_some());
        assert!(
            view.read(cx)
                .composer_input()
                .read(cx)
                .value()
                .contains("Cargo.toml")
        );

        // Latest assistant message (row 3) has actions immediately visible without hovering
        window.click(("msg-copy", 3usize), cx);
        assert!(view.read(cx).state().copied_message_id.is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn native_mermaid_sequence_and_state_diagrams_render_cleanly(cx: &mut TestAppContext) {
    let mut state = shale_ui::demo_math_mermaid_state();
    let conv_id = state.active_tree.as_ref().unwrap().conversation().id;
    let parent_id = state.active_messages().last().map(|m| m.id);
    let seq_and_state = shale_core::Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sequence diagram:\n\n```mermaid\nsequenceDiagram\n    participant UI as Shale UI\n    participant Engine as ShaleEngine\n    UI->>Engine: SendMessage\n    Engine-->>UI: StreamDelta\n```\n\nState diagram:\n\n```mermaid\nstateDiagram-v2\n    [*] --> Idle\n    Idle --> Streaming\n    Streaming --> [*]\n```",
        MessageStatus::Complete,
    );
    if let Some(tree) = &mut state.active_tree {
        let _ = tree.insert_message(seq_and_state);
    }

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        assert!(
            window
                .find("mermaid-card-r2-b1")
                .label()
                .is_some_and(|l| l.contains("sequenceDiagram"))
        );
        assert!(
            window
                .find("mermaid-card-r2-b3")
                .label()
                .is_some_and(|l| l.contains("stateDiagram-v2"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn stopped_message_renders_badge_partial_usage_continue_action_and_never_zero_tps(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    let conv = Conversation::new("Stopped Message Test");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Explain Rust async cancellation.");
    let asst = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4o",
        "Async cancellation in Rust happens when a Future is dropped before completion.",
        MessageStatus::Streaming,
    );
    let asst_id = asst.id;
    let tree = ConversationTree::from_messages(conv, vec![user, asst]).expect("valid tree");
    state.active_tree = Some(tree);
    state.token_rate_samples.clear();

    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // 1) Finish stream as Cancelled with partial usage & positive tok/s.
        let partial_usage = TokenUsage {
            input_tokens: 0,
            output_tokens: 224,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        };
        let partial_latency = ResponseLatency::from_metrics(136, 3_200, 224);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: Some(partial_usage),
                    latency: Some(partial_latency),
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let badge = window
            .try_find("msg-stopped-badge-1")
            .expect("Stopped badge must render on Cancelled assistant message");
        assert_eq!(badge.label(), Some("Stopped"));

        let telemetry = window
            .try_find("msg-telemetry-1")
            .expect("telemetry strip must render on Cancelled assistant message");
        let telemetry_label = telemetry.label().unwrap_or_default();
        assert!(
            telemetry_label.contains("136ms"),
            "expected TTFT in telemetry, got: {telemetry_label}"
        );
        assert!(
            telemetry_label.contains("tok/s") && !telemetry_label.contains("0 tok/s"),
            "expected non-zero tok/s in telemetry, got: {telemetry_label}"
        );
        assert!(
            telemetry_label.contains("224 tok"),
            "expected partial token count in telemetry, got: {telemetry_label}"
        );

        // Session usage (active_path_usage) must include the cancelled turn's partial tokens.
        let session_usage = view
            .read(cx)
            .state()
            .active_tree
            .as_ref()
            .expect("active tree")
            .active_path_usage();
        assert_eq!(session_usage.output_tokens, 224);

        // Clicking Continue emits SendMessage anchored to the stopped assistant message.
        cmds.lock().unwrap().clear();
        assert!(window.try_find("msg-continue-1").is_some());
        window.click("msg-continue-1", cx);
        let emitted: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            AppCommand::SendMessage {
                conversation_id,
                parent_id,
                content,
                ..
            } if *conversation_id == conv_id
                && *parent_id == Some(asst_id)
                && content == "Continue"
        ));

        // 2) Even if a message has latency with 0 tok/s (e.g. cancelled before any output tokens),
        //    the UI must NEVER render "0 tok/s" and must not push 0.0 into token_rate_samples.
        let samples_before = view.read(cx).state().token_rate_samples.len();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: None,
                    latency: Some(ResponseLatency::from_metrics(136, 136, 0)),
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).state().token_rate_samples.len(),
            samples_before,
            "0 tok/s latency must not be pushed into token_rate_samples"
        );
        let zero_tps_telemetry = window
            .try_find("msg-telemetry-1")
            .expect("telemetry strip should still show TTFT");
        let zero_tps_label = zero_tps_telemetry.label().unwrap_or_default();
        assert_eq!(zero_tps_label, "136ms");
        assert!(!zero_tps_label.contains("0 tok/s"));

        // 3) Complete messages must NOT show the Stopped badge or Continue button.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: Some(partial_usage),
                    latency: Some(partial_latency),
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("msg-stopped-badge-1").is_none());
        assert!(window.try_find("msg-continue-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn active_path_cache_branch_navigation_and_invalidation(cx: &mut TestAppContext) {
    let state = demo_showcase_state();
    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let initial_rebuilds = view.read(cx).state().active_path_cache_rebuilds();
        assert!(initial_rebuilds >= 1);

        // Rendering additional frames without tree mutations must not rebuild the cache.
        for _ in 0..5 {
            window.render_frame(cx);
        }
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            initial_rebuilds,
            "steady-state frames must reuse the cached active path"
        );

        // Demo showcase has a branched message with 3 siblings starting at 2/3 (index 1 of 3).
        let branched_row = view
            .read(cx)
            .state()
            .first_branched_row()
            .expect("demo showcase has a branched row");
        let node_before = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("branched node");
        assert_eq!(node_before.sibling_count, 3);
        assert_eq!(node_before.sibling_index, 1);
        assert!(node_before.prev_sibling_id.is_some());
        assert!(node_before.next_sibling_id.is_some());
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        // Switch to previous branch via UI click: cache must rebuild once and update sibling metadata.
        window.click("branch-prev", cx);
        window.render_frame(cx);
        let rebuilds_after_prev = view.read(cx).state().active_path_cache_rebuilds();
        assert_eq!(rebuilds_after_prev, initial_rebuilds + 1);
        let node_prev = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("prev sibling node");
        assert_eq!(node_prev.sibling_index, 0);
        assert_eq!(node_prev.sibling_count, 3);
        assert_eq!(node_prev.prev_sibling_id, None);
        assert_eq!(node_prev.next_sibling_id, Some(node_before.message_id));
        assert_eq!(window.find("branch-counter").label(), Some("1/3"));

        // Switch back to next branch via UI click: cache must rebuild once and restore 2/3.
        window.click("branch-next", cx);
        window.render_frame(cx);
        let rebuilds_after_next = view.read(cx).state().active_path_cache_rebuilds();
        assert_eq!(rebuilds_after_next, rebuilds_after_prev + 1);
        let node_next = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("next sibling node");
        assert_eq!(node_next.message_id, node_before.message_id);
        assert_eq!(node_next.sibling_index, 1);
        assert_eq!(node_next.sibling_count, 3);
        assert_eq!(node_next.prev_sibling_id, Some(node_prev.message_id));
        assert_eq!(node_next.next_sibling_id, node_before.next_sibling_id);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        // Approving the primary pending tool call must invalidate the cached first pending call.
        assert!(view.read(cx).state().first_pending_tool_call().is_some());
        window.click("mcp-approve-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().first_pending_tool_call(), None);
        assert!(
            cmds.lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::ApproveToolCall { .. }))
        );

        // Subsequent steady-state frames must again perform zero cache rebuilds.
        let rebuilds_after_approve = view.read(cx).state().active_path_cache_rebuilds();
        for _ in 0..3 {
            window.render_frame(cx);
        }
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_after_approve
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn ten_thousand_message_multi_frame_render_budget_and_zero_cache_rebuilds(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let rebuilds_after_warmup = view.read(cx).state().active_path_cache_rebuilds();
        let frame_targets = [
            0usize, 500, 1_500, 3_000, 4_500, 6_000, 7_500, 9_000, 9_990, 5_000, 2_000, 100,
        ];
        let mut frame_ms = Vec::with_capacity(frame_targets.len());

        for &target in &frame_targets {
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(target, cx));
            });
            let start = Instant::now();
            window.render_frame(cx);
            frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }

        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_after_warmup,
            "rendering {} frames on a 10k thread must not rebuild the active-path cache",
            frame_targets.len()
        );

        frame_ms.sort_by(|a, b| a.total_cmp(b));
        let p50_ms = frame_ms[frame_ms.len() / 2];
        #[cfg(debug_assertions)]
        let max_p50_ms = 2_500.0;
        #[cfg(not(debug_assertions))]
        let max_p50_ms = 50.0;
        assert!(
            p50_ms < max_p50_ms,
            "10k thread multi-frame render p50 exceeded budget: {p50_ms:.2} ms (budget {max_p50_ms:.1} ms, samples: {frame_ms:?})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn tool_output_collapsed_skips_cache_and_expanded_caps_preview(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Tool output perf");
    let conv_id = conv.id;
    let user_msg = Message::user(conv_id, None, "Read big file");
    let mut asst_msg = Message::assistant(
        conv_id,
        Some(user_msg.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Done reading file.",
        MessageStatus::Complete,
    );
    let mut tc = ToolCallRecord::pending("fs", "read_file", json!({"path": "big.log"}));
    tc.approval = ToolApprovalState::Approved;
    // 64 KiB multi-byte UTF-8 tool output (4x the 16 KiB expanded preview cap).
    let big_output = "🚀log-entry\n".repeat(4_800);
    assert!(
        big_output.len()
            > shale_ui::views::tool_output_preview::MAX_EXPANDED_OUTPUT_PREVIEW_BYTES * 2
    );
    tc.output = Some(shale_core::ToolCallOutput {
        content: big_output,
        is_error: false,
        structured_content: None,
    });
    asst_msg.tool_calls.push(tc);

    let tree = ConversationTree::from_messages(conv, vec![user_msg, asst_msg])
        .expect("build conversation tree");
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        // Collapsed frame must never build or cache a preview of the 64 KiB output.
        assert_eq!(
            view.read(cx).cached_tool_output_preview_count(),
            0,
            "collapsed tool output must not allocate or cache a preview"
        );
        assert!(window.try_find(("mcp-out-scroll", 16usize)).is_none());

        // Expand the output via the real toggle button and render.
        window.click(("mcp-out-toggle", 16usize), cx);
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).cached_tool_output_preview_count(),
            1,
            "expanding tool output must populate the SharedString preview cache"
        );
        let preview_label = window
            .find(("mcp-out-scroll", 16usize))
            .label()
            .expect("expanded output box exposes preview text")
            .to_string();
        assert!(
            preview_label.len()
                <= shale_ui::views::tool_output_preview::MAX_EXPANDED_OUTPUT_PREVIEW_BYTES,
            "expanded preview must be capped at MAX_EXPANDED_OUTPUT_PREVIEW_BYTES, got {} bytes",
            preview_label.len()
        );
        assert!(
            window.try_find(("mcp-out-truncated", 16usize)).is_some(),
            "truncated expanded output must show a truncation notice"
        );
        assert!(
            window.try_find(("mcp-out-copy", 16usize)).is_some(),
            "truncated expanded output must offer a Copy full output action"
        );

        // Re-rendering keeps the single cached entry without rebuilding.
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_tool_output_preview_count(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn streaming_caret_appears_during_active_streaming_and_clears_on_complete(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = shale_core::Conversation::new("Streaming Caret Test");
    let conv_id = conv.id;
    let user = shale_core::Message::user(conv_id, None, "Explain springs");
    let asst = shale_core::Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "Streaming token",
        shale_core::MessageStatus::Streaming,
    );
    let assistant_id = asst.id;
    let tree = shale_core::ConversationTree::from_messages(conv, vec![user, asst])
        .expect("valid conversation tree");
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // 1. Thread streaming caret appears while streaming and disappears on StreamFinished.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id: conv_id,
                    message_id: assistant_id,
                    text_delta: " output".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let thread_caret_id =
            gpui_kit::SharedString::from(format!("stream-caret-msg-{}", assistant_id.as_uuid()));
        assert!(
            window.try_find(thread_caret_id.clone()).is_some(),
            "expected streaming caret while assistant message is streaming"
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: assistant_id,
                    usage: None,
                    latency: None,
                    status: shale_core::MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window.try_find(thread_caret_id).is_none(),
            "streaming caret must disappear once stream completes"
        );

        // 2. Quick Ask streaming caret appears during active Quick Ask stream and clears on completion.
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask_open = true;
            v.state_mut().quick_ask.is_streaming = true;
            v.state_mut().quick_ask.response = "Quick answer…".into();
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-quick-ask").is_some(),
            "expected streaming caret in Quick Ask while streaming"
        );

        view.update(cx, |v, cx| {
            v.state_mut().quick_ask.is_streaming = false;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-quick-ask").is_none(),
            "Quick Ask streaming caret must disappear once streaming stops"
        );

        // 3. Arena column stagger entrance + Arena streaming caret (and reduced_motion compatibility).
        window.click("mode-arena", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-arena-view").is_some());

        view.update(cx, |v, cx| {
            if let Some(sess) = v.state_mut().arena_session.as_mut()
                && let Some(col) = sess.columns.first_mut()
            {
                col.status = shale_core::MessageStatus::Streaming;
                col.content = "Arena streaming chunk".into();
            }
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-arena-0").is_some(),
            "expected streaming caret in actively streaming Arena column"
        );

        // Switching to reduced_motion keeps the static caret visible and snaps column stagger cleanly.
        view.update(cx, |v, cx| {
            v.state_mut().reduced_motion = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("stream-caret-arena-0").is_some());
    })
    .unwrap();
}

fn make_test_attachment(
    kind: shale_core::AttachmentKind,
    name: &str,
    mime: &str,
    body: &str,
) -> shale_core::Attachment {
    shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        kind,
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        size_bytes: body.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(body.as_bytes())),
    }
}

fn run_concurrent_two_window_create_order_case(cx: &mut TestAppContext, deliver_b_first: bool) {
    let mut state_a = shale_ui::ShaleUiState::default();
    state_a.multi_window_scoped = true;
    state_a.accept_initial_conversation = false;

    let mut state_b = shale_ui::ShaleUiState::default();
    state_b.multi_window_scoped = true;
    state_b.accept_initial_conversation = false;

    let (handle_a, view_a, cmds_a) = mount_window(cx, state_a);
    let (handle_b, view_b, cmds_b) = mount_window(cx, state_b);

    let att_a1 = make_test_attachment(
        shale_core::AttachmentKind::File,
        "window_a.rs",
        "text/plain",
        "fn alpha() {}",
    );
    let att_a2 = make_test_attachment(
        shale_core::AttachmentKind::Image,
        "diagram_a.png",
        "image/png",
        "fake-png-a",
    );
    let att_b = make_test_attachment(
        shale_core::AttachmentKind::TextSnippet,
        "window_b.md",
        "text/markdown",
        "# Beta notes",
    );

    // Submit distinct first messages + attachments in both blank windows before either create resolves.
    let req_a = cx
        .update_window(handle_a.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view_a.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value("Window A initial prompt", window, cx);
            });
            view_a.update(cx, |v, cx| {
                v.state_mut().composer_attachments = vec![att_a1.clone(), att_a2.clone()];
                cx.notify();
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);

            let cmds = cmds_a.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "Window A must not send before ConversationCreated arrives"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::CreateConversation { request_id, .. } => *request_id,
                    _ => None,
                })
                .expect("Window A CreateConversation must carry request_id")
        })
        .unwrap();

    let req_b = cx
        .update_window(handle_b.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view_b.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value("Window B initial prompt", window, cx);
            });
            view_b.update(cx, |v, cx| {
                v.state_mut().composer_attachments = vec![att_b.clone()];
                cx.notify();
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);

            let cmds = cmds_b.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "Window B must not send before ConversationCreated arrives"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::CreateConversation { request_id, .. } => *request_id,
                    _ => None,
                })
                .expect("Window B CreateConversation must carry request_id")
        })
        .unwrap();

    assert_ne!(
        req_a, req_b,
        "concurrent CreateConversation requests across windows must have distinct request_ids"
    );

    let conv_a = shale_core::Conversation::new("Window A initial prompt");
    let conv_a_id = conv_a.id;
    let tree_a = shale_core::ConversationTree::new(conv_a);

    let conv_b = shale_core::Conversation::new("Window B initial prompt");
    let conv_b_id = conv_b.id;
    let tree_b = shale_core::ConversationTree::new(conv_b);

    let ev_a = CoreEvent::ConversationCreated {
        request_id: Some(req_a),
        tree: Box::new(tree_a),
    };
    let ev_b = CoreEvent::ConversationCreated {
        request_id: Some(req_b),
        tree: Box::new(tree_b),
    };

    let broadcast_sequence = if deliver_b_first {
        vec![ev_b, ev_a]
    } else {
        vec![ev_a, ev_b]
    };

    // Deliver every broadcast event to BOTH windows (mirroring window_bridge.rs).
    for ev in broadcast_sequence {
        cx.update_window(handle_a.into(), |_, window, cx| {
            view_a.update(cx, |v, cx| v.apply_core_event(ev.clone(), window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(handle_b.into(), |_, window, cx| {
            view_b.update(cx, |v, cx| v.apply_core_event(ev.clone(), window, cx));
            window.render_frame(cx);
        })
        .unwrap();
    }

    // Assert exact destination conversation ID, parent_id, content, and attachments for Window A.
    let sends_a: Vec<_> = cmds_a
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage {
                conversation_id,
                parent_id,
                content,
                attachments,
                ..
            } => Some((
                *conversation_id,
                *parent_id,
                content.clone(),
                attachments.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        sends_a.len(),
        1,
        "Window A must emit exactly one SendMessage"
    );
    assert_eq!(sends_a[0].0, conv_a_id);
    assert_eq!(sends_a[0].1, None);
    assert_eq!(sends_a[0].2, "Window A initial prompt");
    assert_eq!(sends_a[0].3, vec![att_a1, att_a2]);

    // Assert exact destination conversation ID, parent_id, content, and attachments for Window B.
    let sends_b: Vec<_> = cmds_b
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage {
                conversation_id,
                parent_id,
                content,
                attachments,
                ..
            } => Some((
                *conversation_id,
                *parent_id,
                content.clone(),
                attachments.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        sends_b.len(),
        1,
        "Window B must emit exactly one SendMessage"
    );
    assert_eq!(sends_b[0].0, conv_b_id);
    assert_eq!(sends_b[0].1, None);
    assert_eq!(sends_b[0].2, "Window B initial prompt");
    assert_eq!(sends_b[0].3, vec![att_b]);

    cx.update_window(handle_a.into(), |_, _, cx| {
        assert_eq!(
            view_a.read(cx).state().active_conversation_id(),
            Some(conv_a_id)
        );
        assert!(view_a.read(cx).state().pending_send.is_none());
    })
    .unwrap();
    cx.update_window(handle_b.into(), |_, _, cx| {
        assert_eq!(
            view_b.read(cx).state().active_conversation_id(),
            Some(conv_b_id)
        );
        assert!(view_b.read(cx).state().pending_send.is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn multi_window_concurrent_first_message_creates_route_accurately_in_both_arrival_orders(
    cx: &mut TestAppContext,
) {
    run_concurrent_two_window_create_order_case(cx, false);
    run_concurrent_two_window_create_order_case(cx, true);
}

#[gpui_kit::test]
fn failed_create_restores_composer_draft_and_subsequent_unrelated_load_or_create_never_sends(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.accept_initial_conversation = false;
    let (handle, view, commands) = mount_window(cx, state);

    let att_text = make_test_attachment(
        shale_core::AttachmentKind::File,
        "incident.log",
        "text/plain",
        "ERROR: disk full",
    );
    let att_image = make_test_attachment(
        shale_core::AttachmentKind::Image,
        "capture.png",
        "image/png",
        "png-bytes",
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Investigate failed persistence draft", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().composer_attachments = vec![att_text.clone(), att_image.clone()];
            cx.notify();
        });
        window.render_frame(cx);

        // Submit first message from blank window.
        window.click("composer-send-btn", cx);
        window.render_frame(cx);

        assert!(composer.read(cx).value().is_empty());
        assert!(view.read(cx).state().composer_attachments.is_empty());
        assert!(view.read(cx).state().pending_send.is_some());

        let create_req_id = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::CreateConversation { request_id, .. } => *request_id,
                _ => None,
            })
            .expect("CreateConversation must include request_id");

        // Engine reports creation failure for this request.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationCreateFailed {
                    request_id: Some(create_req_id),
                    error: "Could not create conversation: SQLite I/O error".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Draft text and attachments must be cleanly restored and pending state cleared.
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Investigate failed persistence draft"
        );
        assert_eq!(
            view.read(cx).state().composer_attachments,
            vec![att_text.clone(), att_image.clone()]
        );
        assert!(view.read(cx).state().pending_send.is_none());
        assert!(view.read(cx).state().pending_create_request_id.is_none());
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Create Failed")
        );

        // Now deliver an unrelated existing conversation load (both unrequested broadcast and
        // explicit selection) plus an unrelated window's ConversationCreated.
        let existing_conv = shale_core::Conversation::new("Unrelated Existing Chat");
        let existing_id = existing_conv.id;
        let existing_msg = shale_core::Message::user(existing_id, None, "existing prompt");
        let existing_tree =
            shale_core::ConversationTree::from_messages(existing_conv, vec![existing_msg])
                .expect("existing tree");

        let other_window_tree =
            shale_core::ConversationTree::new(shale_core::Conversation::new("Other Window Thread"));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(existing_tree.clone()),
                },
                window,
                cx,
            );
            v.state_mut().pending_conversation_id = Some(existing_id);
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(existing_tree),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationCreated {
                    request_id: Some(create_req_id.saturating_add(999)),
                    tree: Box::new(other_window_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let cmds = commands.lock().unwrap();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, AppCommand::SendMessage { .. })),
            "unrelated ConversationLoaded / ConversationCreated after a failed create must emit zero SendMessage commands"
        );
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Investigate failed persistence draft"
        );
        assert_eq!(
            view.read(cx).state().composer_attachments,
            vec![att_text, att_image]
        );
    })
    .unwrap();
}
