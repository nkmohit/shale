use super::helpers::*;
use super::*;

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
                    window_id: v.state().window_id,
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
                            cache_creation_tokens: 0,
                            provider_cost_usd: None,
                        }),
                        latency: Some(ResponseLatency::from_metrics(
                            140 + (col_idx as u64) * 30,
                            2100,
                            240,
                        )),
                        cost_usd: Some(0.004),
                        pricing: None,
                        status: MessageStatus::Complete,
                        error_kind: None,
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
fn changing_completed_arena_column_model_resets_session_without_relabeling(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let cols = vec![
            ArenaColumn::new(
                ProviderKind::Anthropic,
                shale_core::DEFAULT_MODEL_ID,
                ModelParams::default(),
            ),
            ArenaColumn::new(
                ProviderKind::OpenAi,
                shale_core::DEFAULT_OPENAI_MODEL_ID,
                ModelParams::default(),
            ),
        ];
        let session = ArenaSession::new("Compare Rust vs Go", cols).unwrap();
        let session_id = session.id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for (idx, body) in ["ORIGINAL ANSWER 0", "ORIGINAL ANSWER 1"]
                .into_iter()
                .enumerate()
            {
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index: idx,
                        text_delta: body.into(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index: idx,
                        usage: None,
                        latency: None,
                        cost_usd: None,
                        pricing: None,
                        status: MessageStatus::Complete,
                        error_kind: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        window.click("arena-pick-winner-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            Some(0)
        );
        assert!(window.try_find("arena-copy-winner").is_some());
        assert!(window.try_find("arena-continue-winner").is_some());
        assert!(window.try_find("arena-continue-chat-0").is_some());

        // Re-picking the same model keeps the completed session intact.
        let before_model = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .unwrap()
            .columns[0]
            .model_id
            .clone();
        let options = view.read(cx).state().filtered_model_picker_options("");
        let same_idx = options
            .iter()
            .position(|o| o.provider == ProviderKind::Anthropic && o.model_id == before_model)
            .expect("current model in catalog");
        window.click("arena-col-model-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        window.click(
            gpui_kit::SharedString::from(format!("model-picker-option-{same_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert!(view.read(cx).state().arena_session.is_some());

        // Picking a different model clears the completed session instead of relabeling it.
        let target_idx = options
            .iter()
            .position(|o| o.model_id != before_model)
            .expect("at least one alternate model in catalog");
        let chosen_model = options[target_idx].model_id.clone();
        window.click("arena-col-model-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        window.click(
            gpui_kit::SharedString::from(format!("model-picker-option-{target_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());

        let state = view.read(cx).state();
        assert!(
            state.arena_session.is_none(),
            "changing a completed Arena column's model must clear the session"
        );
        assert_eq!(state.arena_slots.len(), 2);
        assert_eq!(state.arena_slots[0].model_id, chosen_model);
        assert_eq!(
            state.arena_slots[1].model_id,
            shale_core::DEFAULT_OPENAI_MODEL_ID
        );
        assert!(window.try_find("arena-copy-winner").is_none());
        assert!(window.try_find("arena-continue-winner").is_none());
        assert!(window.try_find("arena-continue-chat-0").is_none());
        assert!(window.try_find("arena-slot-choose-0").is_some());
        assert!(window.try_find("arena-slot-choose-1").is_some());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .all(|c| !matches!(c, AppCommand::PromoteQuickAsk { .. })),
        "no PromoteQuickAsk may be emitted after changing a completed column's model"
    );
}

#[gpui_kit::test]
fn arena_live_winner_badges_and_myers_diff_toggle(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Auto-computed live badges across columns: Fastest TTFT, Lowest Cost, Highest tok/s
        assert!(window.try_find("arena-badge-fastest-3").is_some());
        assert!(window.try_find("arena-badge-cheapest-3").is_some());
        assert!(window.try_find("arena-badge-tps-1").is_some());

        // Toggle Myers Diff vs Winner ON
        assert!(!view.read(cx).state().arena_diff_mode);
        window.click("arena-diff-toggle", cx);
        assert!(view.read(cx).state().arena_diff_mode);
        assert!(window.try_find("arena-diff-baseline-0").is_some());
        assert!(window.try_find("arena-diff-view-1").is_some());
        assert!(window.try_find("arena-diff-view-2").is_some());
        assert!(window.try_find("arena-diff-view-3").is_some());

        // Toggle OFF cleanly returns to Markdown
        window.click("arena-diff-toggle", cx);
        assert!(!view.read(cx).state().arena_diff_mode);
        assert!(window.try_find("arena-diff-view-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_columns_without_a_measured_rate_show_a_dash_and_skip_the_tps_badge(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let columns = &mut state.arena_session.as_mut().expect("arena session").columns;
    // Column 0 was buffered by its provider: 350 tokens in one chunk after 900 ms.
    columns[0].latency = Some(ResponseLatency::from_metrics(900, 900, 350));
    columns[1].latency = Some(ResponseLatency::from_metrics(200, 2_200, 200));
    columns[2].latency = Some(ResponseLatency::from_metrics(200, 2_200, 100));
    columns[3].latency = None;
    let (handle, _view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-badge-tps-1").is_some());
        for ix in [0usize, 2, 3] {
            let badge = gpui_kit::SharedString::from(format!("arena-badge-tps-{ix}"));
            assert!(window.try_find(badge).is_none(), "column {ix}");
        }
        assert_eq!(
            window.find(("arena-col-tps", 0usize)).label(),
            Some("Throughput —")
        );
        let measured = window.find(("arena-col-tps", 1usize));
        assert!(measured.label().is_some_and(|l| l.contains("100")));
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_failed_columns_show_inline_errors_disable_actions_and_skip_badges(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, commands) = mount_window(cx, state);

    let auth_error = "authentication failed: Anthropic: API key is not configured";
    let timeout_error = "stream interrupted: upstream timeout";
    let partial_text = "Partial answer before timeout";

    cx.update_window(handle.into(), |_, window, cx| {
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
        let session = ArenaSession::new("Compare error handling", cols).unwrap();
        let session_id = session.id;

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );

            // Col 0: immediate error with synthetic fastest/cheapest telemetry -> must NOT win badges.
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: Some(ResponseLatency::from_metrics(10, 100, 500)),
                    cost_usd: Some(0.0),
                    pricing: None,
                    status: MessageStatus::Error(auth_error.into()),
                    error_kind: None,
                },
                window,
                cx,
            );

            // Col 1: partial streamed delta followed by error -> must preserve partial text + show error card.
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 1,
                    text_delta: partial_text.into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 1,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Error(timeout_error.into()),
                    error_kind: None,
                },
                window,
                cx,
            );

            // Col 2: valid completed response.
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 2,
                    text_delta: "Complete answer from Gemini.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 2,
                    usage: Some(TokenUsage {
                        input_tokens: 80,
                        output_tokens: 160,
                        reasoning_tokens: 0,
                        cached_tokens: 0,
                        cache_creation_tokens: 0,
                        provider_cost_usd: None,
                    }),
                    latency: Some(ResponseLatency::from_metrics(180, 1500, 160)),
                    cost_usd: Some(0.005),
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );

            // Col 3: completed but empty response -> must also block Pick winner / Continue.
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 3,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Inline error cards render with the exact error messages.
        assert!(window.try_find("arena-col-error-0").is_some());
        assert_eq!(
            window.find("arena-col-error-msg-0").label(),
            Some(auth_error)
        );
        assert!(window.try_find("arena-col-partial-0").is_none());

        // Partial streamed text is preserved alongside the inline error card.
        assert!(window.try_find("arena-col-partial-1").is_some());
        assert_eq!(
            window.find("arena-col-partial-1").label(),
            Some("Column 2 partial reply")
        );
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .unwrap()
                .columns[1]
                .content,
            partial_text
        );
        assert!(window.try_find("arena-col-error-1").is_some());
        assert_eq!(
            window.find("arena-col-error-msg-1").label(),
            Some(timeout_error)
        );

        // The error text is read once: the card around it is named after its heading.
        assert_eq!(
            window.find("arena-col-error-1").label(),
            Some("Request failed")
        );

        // Telemetry reads as one text, with only the values that are known.
        let telemetry = |idx: usize| {
            window
                .find(format!("arena-col-telemetry-{idx}"))
                .label()
                .map(str::to_owned)
                .expect("the telemetry strip exposes its values")
        };
        assert!(telemetry(0).starts_with("Column 1: First token 10ms, "));
        assert_eq!(telemetry(1), "Column 2: failed, no telemetry");
        let complete = telemetry(2);
        assert!(
            complete.starts_with("Column 3: First token 180ms, ")
                && complete.contains("240 tokens, cost $"),
            "{complete}"
        );
        assert_eq!(telemetry(3), "Column 4: no telemetry");

        // Completed column renders normally without an error card.
        assert!(window.try_find("arena-col-error-2").is_none());

        // Failed column 0 must NEVER win Fastest TTFT / Lowest Cost / Highest tok/s badges.
        assert!(window.try_find("arena-badge-fastest-0").is_none());
        assert!(window.try_find("arena-badge-cheapest-0").is_none());
        assert!(window.try_find("arena-badge-tps-0").is_none());

        // Completed column 2 wins the speed/cost badges instead.
        assert!(window.try_find("arena-badge-fastest-2").is_some());
        assert!(window.try_find("arena-badge-cheapest-2").is_some());
        assert!(window.try_find("arena-badge-tps-2").is_some());

        // Failed columns (0, 1) and empty column (3) cannot be picked as winner or continued.
        for blocked_idx in [0usize, 1, 3] {
            window.click(
                gpui_kit::SharedString::from(format!("arena-pick-winner-{blocked_idx}")),
                cx,
            );
            assert_eq!(
                view.read(cx)
                    .state()
                    .arena_session
                    .as_ref()
                    .and_then(|s| s.winner),
                None,
                "column {blocked_idx} must not be pickable as winner"
            );

            window.click(
                gpui_kit::SharedString::from(format!("arena-continue-chat-{blocked_idx}")),
                cx,
            );
            assert_eq!(
                view.read(cx).state().mode,
                AppMode::Arena,
                "column {blocked_idx} must not continue into Chat"
            );
        }

        // Valid completed column 2 CAN be picked as winner.
        window.click("arena-pick-winner-2", cx);
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            Some(2)
        );

        // Configure provider button on failed column navigates to Settings -> Providers.
        window.click("arena-col-configure-provider-0", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(
            view.read(cx).state().settings_tab,
            shale_ui::SettingsTab::Providers
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .all(|c| !matches!(c, AppCommand::PromoteQuickAsk { .. })),
        "blocked columns must not emit PromoteQuickAsk"
    );
    assert_eq!(
        cmds.iter()
            .filter(|c| matches!(c, AppCommand::PickArenaWinner { .. }))
            .count(),
        1
    );
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::PickArenaWinner {
            column_index: 2,
            ..
        }
    )));
}

#[gpui_kit::test]
fn arena_zero_clone_render_reuses_column_buffers_and_reads_live_state_on_click(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;

    let mut cols = vec![
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::Ollama, "llama3.3", ModelParams::default()),
    ];
    cols[0].content = "OpenAI initial response".into();
    cols[0].status = MessageStatus::Streaming;
    cols[1].content = "Anthropic response".into();
    cols[1].status = MessageStatus::Complete;
    cols[2].content = "Google response for chat promotion".into();
    cols[2].status = MessageStatus::Complete;
    cols[3].content = "Ollama response".into();
    cols[3].status = MessageStatus::Complete;

    let session =
        ArenaSession::new("Compare zero-copy arena rendering", cols).expect("valid arena session");
    let session_id = session.id;
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });

    let (handle, view, cmds) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        // Frame 1 populates the prompt + 4 column caches once.
        window.render_frame(cx);
        let content_allocs_f1 = view.read(cx).state().arena_content_cache_allocations();
        let prompt_allocs_f1 = view.read(cx).state().arena_prompt_cache_allocations();
        assert_eq!(content_allocs_f1, 4);
        assert_eq!(prompt_allocs_f1, 1);

        // Subsequent re-renders with no content mutations allocate 0 column or prompt buffers.
        for _ in 0..3 {
            window.render_frame(cx);
        }
        assert_eq!(
            view.read(cx).state().arena_content_cache_allocations(),
            content_allocs_f1,
            "idle Arena re-renders must not reallocate column text"
        );
        assert_eq!(
            view.read(cx).state().arena_prompt_cache_allocations(),
            prompt_allocs_f1,
            "idle Arena re-renders must not reallocate prompt text"
        );

        // Streaming a delta to column 0 reallocates ONLY column 0 (columns 1..4 stay cached).
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 0,
                    text_delta: " + streamed tail".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().arena_content_cache_allocations(),
            content_allocs_f1 + 1,
            "single-column delta must only reallocate that column's SharedString"
        );
        assert_eq!(
            view.read(cx).state().arena_prompt_cache_allocations(),
            prompt_allocs_f1
        );

        // Completing column 0 and picking it as winner allocates 0 additional text buffers.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        window.click("arena-pick-winner-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().arena_content_cache_allocations(),
            content_allocs_f1 + 1,
            "picking a winner must not reallocate column text"
        );

        // Copy winner reads live streamed content from state (not stale closure capture).
        window.click("arena-copy-winner", cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("OpenAI initial response + streamed tail".to_owned()),
            "Copy winner must copy the live streamed response from state"
        );

        // Continue winner in chat emits PromoteQuickAsk with live prompt and streamed response.
        cmds.lock().unwrap().clear();
        window.click("arena-continue-winner", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let recorded = cmds.lock().unwrap();
            assert!(
                recorded.iter().any(|cmd| matches!(
                    cmd,
                    AppCommand::PromoteQuickAsk {
                        prompt,
                        response,
                        provider: ProviderKind::OpenAi,
                        model_id,
                        ..
                    } if prompt == "Compare zero-copy arena rendering"
                        && response == "OpenAI initial response + streamed tail"
                        && model_id == "gpt-4.1"
                )),
                "Continue winner must emit PromoteQuickAsk with live state content"
            );
        }

        // Switch back to Arena and verify per-column Continue button reads column 2 from state.
        view.update(cx, |v, cx| {
            v.set_mode(AppMode::Arena, window, cx);
        });
        window.render_frame(cx);
        cmds.lock().unwrap().clear();
        window.click("arena-continue-chat-2", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let recorded = cmds.lock().unwrap();
            assert!(
                recorded.iter().any(|cmd| matches!(
                    cmd,
                    AppCommand::PromoteQuickAsk {
                        prompt,
                        response,
                        provider: ProviderKind::Google,
                        model_id,
                        ..
                    } if prompt == "Compare zero-copy arena rendering"
                        && response == "Google response for chat promotion"
                        && model_id == "gemini-2.5-pro"
                )),
                "Per-column Continue button must emit PromoteQuickAsk with live column content"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_four_way_narrow_900x600_and_1024x700_keeps_identities_badges_and_controls_readable(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.sidebar_collapsed = false;
    state.arena_sync_scroll = true;
    state.reduced_motion = true;

    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    let win: gpui_kit::AnyWindowHandle = handle.into();

    let expected_models = [
        "claude-sonnet-5-5",
        "gpt-6.2-sol",
        "gemini-4-hydrogen",
        "qwen4:35b-a3b",
    ];

    let verify_narrow_viewport = |window: &mut gpui_kit::Window,
                                  cx: &mut gpui_kit::App,
                                  vw: f32,
                                  vh: f32,
                                  scale: f32| {
        let min_col_w = if scale >= 1.35 { 360.0 } else { 269.0 };
        let min_label_w = if scale >= 1.35 { 160.0 } else { 120.0 };

        // Top bar actions must stay inside the viewport horizontally at both 100% and 140%.
        for top_id in [
            "arena-copy-winner",
            "arena-continue-winner",
            "arena-diff-toggle",
            "arena-sync-scroll",
            "arena-blind-toggle",
            "arena-add-column",
        ] {
            let b = window.find(top_id).bounds();
            assert!(
                f32::from(b.left()) >= 238.0 && f32::from(b.right()) <= vw + 0.5,
                "{top_id} overflowed at {vw}x{vh} scale={scale}: bounds={b:?}"
            );
            assert!(
                f32::from(b.size.width) > 20.0 && f32::from(b.size.height) > 12.0,
                "{top_id} collapsed at {vw}x{vh} scale={scale}: bounds={b:?}"
            );
        }

        // Column jump nav strip must render and keep all 4 model pills inside viewport bounds.
        assert!(
            window.try_find("arena-column-nav").is_some(),
            "narrow 4-way Arena at {vw}x{vh} scale={scale} must show column navigation strip"
        );
        for (idx, expected_model) in expected_models.iter().enumerate() {
            let nav_id = gpui_kit::SharedString::from(format!("arena-col-nav-{idx}"));
            let nav_snap = window.find(nav_id.clone());
            let nav_b = nav_snap.bounds();
            assert!(
                nav_snap
                    .label()
                    .is_some_and(|label| label.contains(expected_model)),
                "{nav_id} should expose model identity {expected_model}, got {:?}",
                nav_snap.label()
            );
            assert!(
                f32::from(nav_b.left()) >= 238.0 && f32::from(nav_b.right()) <= vw + 0.5,
                "{nav_id} overflowed viewport at {vw}x{vh} scale={scale}: bounds={nav_b:?}"
            );
        }

        let vp = window.find("arena-columns-viewport").bounds();
        assert!(
            f32::from(vp.right()) <= vw + 0.5,
            "viewport overflowed window at {vw}x{vh}: {vp:?}"
        );

        // Jump to each of the 4 columns and confirm readable width, unclipped model identity,
        // and reachable winner/continue controls inside the visible viewport.
        for (idx, expected_model) in expected_models.iter().enumerate() {
            let nav_id = gpui_kit::SharedString::from(format!("arena-col-nav-{idx}"));
            window.click(nav_id, cx);
            window.render_frame(cx);

            let col_id = gpui_kit::SharedString::from(format!("arena-col-{idx}"));
            let col_b = window.find(col_id.clone()).bounds();
            assert!(
                f32::from(col_b.size.width) >= min_col_w,
                "{col_id} too narrow at {vw}x{vh} scale={scale}: width={}",
                f32::from(col_b.size.width)
            );
            assert!(
                f32::from(col_b.left()) >= f32::from(vp.left()) - 1.5
                    && f32::from(col_b.right()) <= f32::from(vp.right()) + 1.5,
                "{col_id} not brought into viewport at {vw}x{vh} scale={scale}: col={col_b:?}, vp={vp:?}"
            );

            let label_id = gpui_kit::SharedString::from(format!("arena-col-model-label-{idx}"));
            let label_snap = window.find(label_id.clone());
            assert_eq!(
                window.find(format!("arena-col-model-{idx}")).label(),
                Some(format!("Choose model for column {}: {expected_model}", idx + 1).as_str())
            );
            let label_b = label_snap.bounds();
            assert!(
                f32::from(label_b.size.width) >= min_label_w,
                "{label_id} crushed at {vw}x{vh} scale={scale}: width={}",
                f32::from(label_b.size.width)
            );
            assert!(
                f32::from(label_b.left()) >= f32::from(col_b.left()) - 0.5
                    && f32::from(label_b.right()) <= f32::from(col_b.right()) + 0.5,
                "{label_id} clipped outside {col_id}: label={label_b:?}, col={col_b:?}"
            );

            let body_id = gpui_kit::SharedString::from(format!("arena-col-body-{idx}"));
            let body_b = window.find(body_id.clone()).bounds();
            assert!(
                f32::from(body_b.size.width) >= min_col_w - 2.0
                    && f32::from(body_b.size.height) >= 120.0,
                "{body_id} too small for readable prose/code at {vw}x{vh} scale={scale}: bounds={body_b:?}"
            );
            assert!(
                f32::from(body_b.left()) >= f32::from(col_b.left()) - 0.5
                    && f32::from(body_b.right()) <= f32::from(col_b.right()) + 0.5,
                "{body_id} overflowed {col_id}: body={body_b:?}, col={col_b:?}"
            );

            let telemetry_id = gpui_kit::SharedString::from(format!("arena-col-telemetry-{idx}"));
            let tel_b = window.find(telemetry_id.clone()).bounds();
            assert!(
                f32::from(tel_b.left()) >= f32::from(col_b.left()) - 0.5
                    && f32::from(tel_b.right()) <= f32::from(col_b.right()) + 0.5,
                "{telemetry_id} overflowed {col_id}: tel={tel_b:?}, col={col_b:?}"
            );

            for btn_prefix in ["arena-pick-winner", "arena-continue-chat"] {
                let btn_id = gpui_kit::SharedString::from(format!("{btn_prefix}-{idx}"));
                let btn_b = window.find(btn_id.clone()).bounds();
                assert!(
                    f32::from(btn_b.left()) >= f32::from(col_b.left()) - 0.5
                        && f32::from(btn_b.right()) <= f32::from(col_b.right()) + 0.5
                        && f32::from(btn_b.right()) <= vw + 0.5
                        && f32::from(btn_b.bottom()) <= vh + 0.5,
                    "{btn_id} clipped at {vw}x{vh} scale={scale}: btn={btn_b:?}, col={col_b:?}"
                );
            }
        }

        // Column 3 is now in view and holds two badges ("Fastest TTFT" and "Lowest Cost"):
        // neither badge may clip past column 3's right edge or badge strip bounds.
        let col3_b = window.find("arena-col-3").bounds();
        let badges3_b = window.find("arena-col-badges-3").bounds();
        for badge_id in ["arena-badge-fastest-3", "arena-badge-cheapest-3"] {
            let b = window.find(badge_id).bounds();
            assert!(
                f32::from(b.left()) >= f32::from(col3_b.left()) - 0.5
                    && f32::from(b.right()) <= f32::from(col3_b.right()) + 0.5,
                "{badge_id} horizontally clipped at {vw}x{vh} scale={scale}: badge={b:?}, col3={col3_b:?}"
            );
            assert!(
                f32::from(b.top()) >= f32::from(badges3_b.top()) - 0.5
                    && f32::from(b.bottom()) <= f32::from(badges3_b.bottom()) + 0.5,
                "{badge_id} vertically clipped at {vw}x{vh} scale={scale}: badge={b:?}, strip={badges3_b:?}"
            );
        }
    };

    // 1) 900x600 at 100% scale
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        verify_narrow_viewport(window, cx, 900.0, 600.0, 1.0);
    })
    .unwrap();

    // 2) 900x600 at 140% scale
    cx.update_window(win, |_, window, cx| {
        view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        verify_narrow_viewport(window, cx, 900.0, 600.0, 1.40);
    })
    .unwrap();

    // 3) 1024x700 at 140% and 100% scale
    cx.simulate_window_resize(win, size(px(1024.), px(700.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        verify_narrow_viewport(window, cx, 1024.0, 700.0, 1.40);

        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        verify_narrow_viewport(window, cx, 1024.0, 700.0, 1.0);

        // Jumping to column 2 and clicking Pick winner still works end-to-end.
        window.click("arena-col-nav-2", cx);
        window.render_frame(cx);
        window.click("arena-pick-winner-2", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            Some(2)
        );
    })
    .unwrap();

    // 4) Back at 900x600, verify synchronized vertical scrolling still works across all 4 columns.
    cx.simulate_window_resize(win, size(px(900.), px(600.)));
    cx.update_window(win, |_, window, cx| {
        let session_id = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .expect("arena session")
            .id;
        view.update(cx, |v, cx| {
            for col_idx in 0..4 {
                let extra = (0..26)
                    .map(|i| format!("\n- Narrow sync line {i} in column {col_idx}"))
                    .collect::<String>();
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index: col_idx,
                        text_delta: extra,
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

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
                "expected column {col_idx} to stay sync-scrolled at 900x600, got {other_y}"
            );
        }
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|c| matches!(
        c,
        AppCommand::PickArenaWinner {
            column_index: 2,
            ..
        }
    )));
}

/// Builds a four-column Arena whose replies are all taller than a column body.
fn long_reply_arena_state() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.sidebar_collapsed = false;
    state.arena_sync_scroll = true;
    state.reduced_motion = true;
    let session = state.arena_session.as_mut().expect("demo arena session");
    for column in &mut session.columns {
        for line in 0..60 {
            column
                .content
                .push_str(&format!("\n- Long reply line {line}"));
        }
    }
    state
}

#[gpui_kit::test]
fn arena_wheel_scrolling_moves_only_the_axis_the_user_scrolled(cx: &mut TestAppContext) {
    let (handle, view, _) =
        mount_window_with_size(cx, long_reply_arena_state(), size(px(900.), px(600.)));
    let win: gpui_kit::AnyWindowHandle = handle.into();
    let offsets = |cx: &mut TestAppContext| {
        cx.update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let view = view.read(cx);
            let track_x = f32::from(view.arena_track_scroll_handle().offset().x);
            let body_y: Vec<f32> = (0..4)
                .map(|idx| f32::from(view.arena_scroll_handle(idx).unwrap().offset().y))
                .collect();
            (track_x, body_y)
        })
        .unwrap()
    };
    let wheel = |cx: &mut TestAppContext, dx: f32, dy: f32| {
        let position = cx
            .update_window(win, |_, window, cx| {
                window.render_frame(cx);
                window.find("arena-col-body-0").bounds().center()
            })
            .unwrap();
        let mut vcx = gpui_kit::VisualTestContext::from_window(win, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui_kit::ScrollDelta::Pixels(point(px(dx), px(dy))),
            ..Default::default()
        });
    };

    // A vertical wheel over a reply scrolls the replies and leaves the column track in place.
    wheel(cx, 0., -120.);
    let (track_x, body_y) = offsets(cx);
    assert_eq!(track_x, 0.0, "vertical wheel moved the column track");
    assert!(
        body_y.iter().all(|y| *y < -10.0),
        "vertical wheel must scroll every synchronized reply, got {body_y:?}"
    );

    // A sideways swipe over a reply moves the track and leaves the replies where they were.
    wheel(cx, -100., 0.);
    let (track_x, body_y_after_swipe) = offsets(cx);
    assert!(
        track_x < -10.0,
        "sideways swipe must move the column track, got {track_x}"
    );
    assert_eq!(
        body_y_after_swipe, body_y,
        "sideways swipe scrolled the replies vertically"
    );
}

/// Sends one wheel or trackpad step at `position` and draws the result.
fn wheel_at(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    dx: f32,
    dy: f32,
) {
    gpui_kit::VisualTestContext::from_window(win, cx).simulate_event(gpui::ScrollEvent {
        position,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(dx), px(dy))),
        ..Default::default()
    });
    cx.update_window(win, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

/// Replaces the start of each reply with a one-line code block of the given length.
fn arena_state_with_code_lines(line_lengths: [usize; 4]) -> shale_ui::ShaleUiState {
    let mut state = long_reply_arena_state();
    let session = state.arena_session.as_mut().expect("demo arena session");
    for (column, length) in session.columns.iter_mut().zip(line_lengths) {
        let list = (0..60)
            .map(|line| format!("- Reply line {line}\n"))
            .collect::<String>();
        column.content = format!("```text\n{}\n```\n\n{list}", "x".repeat(length));
    }
    state
}

/// A point on the code line that starts the reply in column `idx`, and the reply's width.
fn code_line_position(
    cx: &mut TestAppContext,
    win: gpui_kit::AnyWindowHandle,
    idx: usize,
) -> (gpui_kit::Point<gpui_kit::Pixels>, f32) {
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let body = window
            .find(gpui_kit::SharedString::from(format!(
                "arena-col-body-{idx}"
            )))
            .bounds();
        (
            point(body.left() + px(60.), body.top() + px(44.)),
            f32::from(body.size.width),
        )
    })
    .unwrap()
}

/// Horizontal track offset and vertical reply offsets.
fn arena_offsets(cx: &mut TestAppContext, view: &Entity<ShaleRootView>) -> (f32, Vec<f32>) {
    cx.read(|cx| {
        let view = view.read(cx);
        (
            f32::from(view.arena_track_scroll_handle().offset().x),
            (0..4)
                .map(|idx| f32::from(view.arena_scroll_handle(idx).unwrap().offset().y))
                .collect(),
        )
    })
}

#[gpui_kit::test]
fn arena_long_code_lines_scroll_sideways_inside_their_block(cx: &mut TestAppContext) {
    use gpui_kit::base::last_horizontal_scroll_claim;

    let lengths = [120, 200, 120, 200];
    let (handle, view, _) = mount_window_with_size(
        cx,
        arena_state_with_code_lines(lengths),
        size(px(900.), px(600.)),
    );
    let win: gpui_kit::AnyWindowHandle = handle.into();

    // Scroll the code in the first two columns to its end, adding up how far it really moved.
    let mut travel = [0.0_f32; 2];
    let mut reply_widths = [0.0_f32; 2];
    for (idx, travelled) in travel.iter_mut().enumerate() {
        let (position, width) = code_line_position(cx, win, idx);
        reply_widths[idx] = width;
        for dx in [-60., -10_000.] {
            let before = last_horizontal_scroll_claim();
            wheel_at(cx, win, position, dx, 0.);
            let claim = last_horizontal_scroll_claim();
            assert_ne!(claim, before, "code in column {idx} did not scroll by {dx}");
            *travelled -= f32::from(claim.unwrap().delta_x());
        }
        assert_eq!(
            arena_offsets(cx, &view),
            (0.0, vec![0.0; 4]),
            "a sideways swipe over code must not move the columns or the replies"
        );
    }

    // The two lines differ only in length, which gives the width of one character. At the end of
    // its travel, a block shows the left padding and border (13px) and the line up to its last
    // character, with only right padding left over.
    let char_width = (travel[1] - travel[0]) / (lengths[1] - lengths[0]) as f32;
    assert!(
        char_width > 1.0,
        "code did not scroll with its length: {travel:?}"
    );
    for (idx, (travelled, reply_width)) in travel.iter().zip(reply_widths).enumerate() {
        let line_end = 13.0 + char_width * lengths[idx] as f32;
        let visible_end = travelled + reply_width - 24.0 - 1.0;
        assert!(
            (0.0..=14.0).contains(&(visible_end - line_end)),
            "column {idx} cannot show the end of its code line: {visible_end} vs {line_end}"
        );
    }

    // A vertical wheel over the code still belongs to the replies.
    let (position, _) = code_line_position(cx, win, 0);
    wheel_at(cx, win, position, 0., -120.);
    let (track_x, body_y) = arena_offsets(cx, &view);
    assert_eq!(track_x, 0.0, "vertical wheel over code moved the columns");
    assert!(body_y.iter().all(|y| *y < -10.0), "replies: {body_y:?}");
}

#[gpui_kit::test]
fn arena_sideways_swipe_over_code_that_fits_moves_the_columns(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window_with_size(
        cx,
        arena_state_with_code_lines([4; 4]),
        size(px(900.), px(600.)),
    );
    let win: gpui_kit::AnyWindowHandle = handle.into();
    let (position, _) = code_line_position(cx, win, 0);
    wheel_at(cx, win, position, -100., 0.);
    let (track_x, body_y) = arena_offsets(cx, &view);
    assert!(
        track_x < -10.0,
        "swipe must move the columns, got {track_x}"
    );
    assert_eq!(body_y, vec![0.0; 4]);
}

#[gpui_kit::test]
fn arena_keyboard_alone_reaches_every_column_and_keeps_focus_in_view(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.sidebar_collapsed = false;
    state.reduced_motion = true;
    // The buttons of a streaming column are disabled, so let every reply finish.
    for column in &mut state.arena_session.as_mut().unwrap().columns {
        column.status = MessageStatus::Complete;
    }
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.), px(600.)));

    // Fewer columns still overflow at 140%, so check them from the widest case down.
    for (col_count, scale) in [(4, 1.0), (4, 1.4), (3, 1.4), (2, 1.4)] {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.set_ui_font_scale(scale, cx);
                let session = v.state_mut().arena_session.as_mut().unwrap();
                session.columns.truncate(col_count);
                session.winner = None;
                v.arena_track_scroll_handle()
                    .set_offset(point(px(0.), px(0.)));
                cx.notify();
            });
            window.render_frame(cx);
            // Start in the toolbar, just before the columns. From here on, only keys are used.
            window.click("arena-sync-scroll", cx);

            let case = format!("{col_count} columns at {scale}");
            let last = col_count - 1;
            let id =
                |prefix: &str, idx: usize| gpui_kit::SharedString::from(format!("{prefix}-{idx}"));
            let is_focused = |window: &gpui_kit::Window, prefix: &str, idx: usize| {
                window.find(id(prefix, idx)).focused() == Some(true)
            };
            let assert_in_view = |window: &gpui_kit::Window, element: gpui_kit::SharedString| {
                let viewport = window.find("arena-columns-viewport").bounds();
                let bounds = window.find(element.clone()).bounds();
                assert!(
                    bounds.left() >= viewport.left() - px(1.5)
                        && bounds.right() <= viewport.right() + px(1.5),
                    "{element} is out of view with {case}: {bounds:?}, viewport {viewport:?}"
                );
            };
            // Presses `key` until `prefix-idx` has focus. Each column that gets focus on the way
            // must be fully in view.
            let walk_to = |window: &mut gpui_kit::Window,
                           cx: &mut gpui_kit::App,
                           key: &str,
                           prefix: &str,
                           idx: usize| {
                for _ in 0..90 {
                    window.press(key, cx);
                    for col in 0..col_count {
                        if [
                            "arena-pick-winner",
                            "arena-continue-chat",
                            "arena-copy-col",
                            "arena-remove-col",
                        ]
                        .iter()
                        .any(|control| is_focused(window, control, col))
                        {
                            assert_in_view(window, id("arena-col", col));
                        }
                    }
                    if is_focused(window, prefix, idx) {
                        return;
                    }
                }
                panic!("{key} never reached {prefix}-{idx} with {case}");
            };

            // The jump button of the last column works with Tab and Enter.
            walk_to(window, cx, "tab", "arena-col-nav", last);
            window.press("enter", cx);
            window.render_frame(cx);
            assert_in_view(window, id("arena-col", last));

            // From there Tab returns to the first column and goes on through the last one.
            walk_to(window, cx, "tab", "arena-pick-winner", 0);
            walk_to(window, cx, "tab", "arena-pick-winner", last);
            window.press("enter", cx);
            window.render_frame(cx);
            let session = view.read(cx).state().arena_session.as_ref().unwrap();
            assert_eq!(session.winner, Some(last), "{case}");
            walk_to(window, cx, "shift-tab", "arena-pick-winner", 0);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn arena_clicking_a_partly_visible_column_does_not_move_it_under_the_pointer(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.sidebar_collapsed = false;
    state.reduced_motion = true;
    state.arena_session.as_mut().unwrap().winner = None;
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Leave column 0 cut off on the left with its "Continue" side still visible.
        view.read(cx)
            .arena_track_scroll_handle()
            .set_offset(point(px(-6.), px(0.)));
        window.render_frame(cx);
        window.click("arena-pick-winner-0", cx);
        window.render_frame(cx);
        let view = view.read(cx);
        assert_eq!(view.state().arena_session.as_ref().unwrap().winner, Some(0));
        assert_eq!(f32::from(view.arena_track_scroll_handle().offset().x), -6.0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_four_columns_fit_default_secondary_window_without_horizontal_scroll(
    cx: &mut TestAppContext,
) {
    // Secondary windows open at 1360x860 with the sidebar expanded.
    let (handle, _, _) =
        mount_window_with_size(cx, long_reply_arena_state(), size(px(1360.), px(860.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("arena-column-nav").is_none(),
            "four columns must fit side by side at 1360x860"
        );
        let viewport = window.find("arena-columns-viewport").bounds();
        for idx in 0..4 {
            let column = window
                .find(gpui_kit::SharedString::from(format!("arena-col-{idx}")))
                .bounds();
            assert!(
                f32::from(column.left()) >= f32::from(viewport.left()) - 0.5
                    && f32::from(column.right()) <= f32::from(viewport.right()) + 0.5,
                "column {idx} is cut off at 1360x860: {column:?}, viewport {viewport:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_narrow_wraps_three_badges_without_clipping_and_resets_track_when_widened(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    state.sidebar_collapsed = false;
    state.reduced_motion = true;

    let mut cols = vec![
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
    for (idx, col) in cols.iter_mut().enumerate() {
        col.content = format!(
            "Column {idx} implementation:\n\n```rust\npub fn coalesce_arena_stream_chunk(column_index: usize, frame_budget_ms: u64) -> bool {{\n    column_index < 4 && frame_budget_ms <= 8\n}}\n```"
        );
        col.status = MessageStatus::Complete;
        col.usage = Some(TokenUsage {
            input_tokens: 180,
            output_tokens: 240,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        });
        col.latency = Some(ResponseLatency::from_metrics(
            if idx == 2 { 85 } else { 220 + idx as u64 * 40 },
            if idx == 2 { 1_200 } else { 3_400 },
            240,
        ));
        col.cost_usd = Some(if idx == 2 { 0.001 } else { 0.009 });
    }
    let session = ArenaSession::new("Compare badge wrapping and code blocks", cols).unwrap();
    state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: state.window_id,
        session: Box::new(session),
    });

    let (handle, view, _) = mount_window_with_size(cx, state, size(px(900.), px(600.)));
    let win: gpui_kit::AnyWindowHandle = handle.into();

    // At 900x600 (100% and 140% scale), column 2 holds all 3 badges: Fastest first token, Lowest Cost, Fastest output.
    // Every badge must stay strictly inside column 2's bounds (wrapping instead of clipping).
    cx.update_window(win, |_, window, cx| {
        for scale in [1.0_f32, 1.40_f32] {
            view.update(cx, |v, cx| v.set_ui_font_scale(scale, cx));
            window.render_frame(cx);
            window.click("arena-col-nav-2", cx);
            window.render_frame(cx);

            let col2_b = window.find("arena-col-2").bounds();
            let strip2_b = window.find("arena-col-badges-2").bounds();
            assert_eq!(
                window.find("arena-badge-fastest-2").label(),
                Some("Fastest first token")
            );
            assert_eq!(
                window.find("arena-badge-tps-2").label(),
                Some("Fastest output")
            );
            for badge_id in [
                "arena-badge-fastest-2",
                "arena-badge-cheapest-2",
                "arena-badge-tps-2",
            ] {
                let b = window.find(badge_id).bounds();
                assert!(
                    f32::from(b.left()) >= f32::from(col2_b.left()) - 0.5
                        && f32::from(b.right()) <= f32::from(col2_b.right()) + 0.5,
                    "{badge_id} clipped horizontally at scale={scale}: badge={b:?}, col2={col2_b:?}"
                );
                assert!(
                    f32::from(b.top()) >= f32::from(strip2_b.top()) - 0.5
                        && f32::from(b.bottom()) <= f32::from(strip2_b.bottom()) + 0.5,
                    "{badge_id} clipped vertically at scale={scale}: badge={b:?}, strip={strip2_b:?}"
                );
            }
        }

        // Jump to column 3 so horizontal track offset is non-zero before widening.
        view.update(cx, |v, cx| v.set_ui_font_scale(1.0, cx));
        window.render_frame(cx);
        window.click("arena-col-nav-3", cx);
        window.render_frame(cx);
        assert!(
            f32::from(view.read(cx).arena_track_scroll_handle().offset().x) < -10.0,
            "jumping to column 3 at 900x600 should scroll horizontal track"
        );
    })
    .unwrap();

    // Widening back to 1440x900 at 100% scale fits all 4 columns side-by-side, hides the
    // column nav strip, and resets the horizontal scroll offset to 0.
    cx.simulate_window_resize(win, size(px(1440.), px(900.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("arena-column-nav").is_none(),
            "wide 1440x900 layout should not show horizontal column nav strip"
        );
        let track_x = f32::from(view.read(cx).arena_track_scroll_handle().offset().x);
        assert!(
            track_x.abs() < 0.5,
            "widening to 1440x900 must reset horizontal track offset, got {track_x}"
        );
        for idx in 0..4 {
            let col_b = window
                .find(gpui_kit::SharedString::from(format!("arena-col-{idx}")))
                .bounds();
            assert!(
                f32::from(col_b.left()) >= 238.0 && f32::from(col_b.right()) <= 1440.5,
                "column {idx} must fit inside 1440px viewport: {col_b:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_continue_in_chat_and_column_continue_display_promoted_thread_in_initiating_window(
    cx: &mut TestAppContext,
) {
    // Window 1 starts on a blank chat (`multi_window_scoped = true`, `accept_initial_conversation = false`)
    // in Arena mode with a completed 4-column session.
    let mut win1_state = demo_showcase_state();
    win1_state.multi_window_scoped = true;
    win1_state.accept_initial_conversation = false;
    win1_state.active_tree = None;
    win1_state.conversations.clear();
    win1_state.mode = AppMode::Arena;

    // Window 2 displays its own existing conversation and must retain it across promotions.
    let mut win2_state = demo_showcase_state();
    win2_state.multi_window_scoped = true;
    win2_state.accept_initial_conversation = false;
    let win2_conv_id = win2_state
        .active_conversation_id()
        .expect("window 2 has active conversation");

    let (handle1, view1, commands1) = mount_window(cx, win1_state);
    let (handle2, view2, _commands2) = mount_window(cx, win2_state);

    // 1. Pick winner (column 2) and click top-bar "Continue in chat".
    let (winner_conv_id, winner_prompt, winner_response) = cx
        .update_window(handle1.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("arena-pick-winner-2", cx);
            window.render_frame(cx);

            commands1.lock().unwrap().clear();
            window.click("arena-continue-winner", cx);
            window.render_frame(cx);

            assert_eq!(view1.read(cx).state().mode, AppMode::Chat);
            let (id, prompt, response) = commands1
                .lock()
                .unwrap()
                .iter()
                .find_map(|cmd| match cmd {
                    AppCommand::PromoteQuickAsk {
                        conversation_id: Some(id),
                        prompt,
                        response,
                        ..
                    } => Some((*id, prompt.clone(), response.clone())),
                    _ => None,
                })
                .expect(
                    "Continue in chat must emit PromoteQuickAsk with pre-allocated conversation_id",
                );
            assert_eq!(view1.read(cx).state().pending_conversation_id, Some(id));
            (id, prompt, response)
        })
        .unwrap();

    let mut winner_conv = Conversation::new(winner_prompt.clone());
    winner_conv.id = winner_conv_id;
    let mut winner_tree = ConversationTree::new(winner_conv);
    let wu = winner_tree
        .insert_message(Message::user(winner_conv_id, None, winner_prompt))
        .unwrap();
    winner_tree
        .insert_message(Message::assistant(
            winner_conv_id,
            Some(wu),
            ProviderKind::Google,
            "gemini-2.5-pro",
            winner_response.clone(),
            MessageStatus::Complete,
        ))
        .unwrap();
    let winner_summary = shale_core::ConversationSummary {
        id: winner_conv_id,
        title: winner_tree.conversation().title.clone(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: winner_tree.conversation().created_at,
        updated_at: winner_tree.conversation().updated_at,
        message_count: 2,
        preview: Some(winner_response.clone()),
    };

    cx.update_window(handle1.into(), |_, window, cx| {
        view1.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(winner_tree.clone()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: winner_summary.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let st = view1.read(cx).state();
        assert_eq!(st.active_conversation_id(), Some(winner_conv_id));
        assert_eq!(st.pending_conversation_id, None);
        assert_eq!(st.active_message_count(), 2);
        assert_eq!(
            st.active_tree.as_ref().unwrap().current_active_path()[1].content,
            winner_response
        );
        assert!(st.conversations.iter().any(|c| c.id == winner_conv_id));
        assert!(window.try_find("sidebar-thread-0").is_some());
    })
    .unwrap();

    cx.update_window(handle2.into(), |_, window, cx| {
        view2.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(winner_tree),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: winner_summary,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view2.read(cx).state().active_conversation_id(),
            Some(win2_conv_id),
            "second window must retain its own conversation after Arena Continue in chat"
        );
        assert!(
            view2
                .read(cx)
                .state()
                .conversations
                .iter()
                .any(|c| c.id == winner_conv_id)
        );
    })
    .unwrap();

    // 2. Return Window 1 to Arena (while old `winner_conv_id` is active) and click per-column "Continue →".
    let (col_conv_id, col_prompt, col_response) = cx
        .update_window(handle1.into(), |_, window, cx| {
            view1.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
            window.render_frame(cx);

            commands1.lock().unwrap().clear();
            window.click("arena-continue-chat-0", cx);
            window.render_frame(cx);

            assert_eq!(view1.read(cx).state().mode, AppMode::Chat);
            let (id, prompt, response) = commands1
                .lock()
                .unwrap()
                .iter()
                .find_map(|cmd| match cmd {
                    AppCommand::PromoteQuickAsk {
                        conversation_id: Some(id),
                        prompt,
                        response,
                        ..
                    } => Some((*id, prompt.clone(), response.clone())),
                    _ => None,
                })
                .expect("Per-column Continue must emit PromoteQuickAsk with pre-allocated conversation_id");
            assert_eq!(view1.read(cx).state().pending_conversation_id, Some(id));
            (id, prompt, response)
        })
        .unwrap();
    assert_ne!(col_conv_id, winner_conv_id);

    let mut col_conv = Conversation::new(col_prompt.clone());
    col_conv.id = col_conv_id;
    let mut col_tree = ConversationTree::new(col_conv);
    let cu = col_tree
        .insert_message(Message::user(col_conv_id, None, col_prompt))
        .unwrap();
    col_tree
        .insert_message(Message::assistant(
            col_conv_id,
            Some(cu),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            col_response.clone(),
            MessageStatus::Complete,
        ))
        .unwrap();
    let col_summary = shale_core::ConversationSummary {
        id: col_conv_id,
        title: col_tree.conversation().title.clone(),
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: col_tree.conversation().created_at,
        updated_at: col_tree.conversation().updated_at,
        message_count: 2,
        preview: Some(col_response.clone()),
    };

    cx.update_window(handle1.into(), |_, window, cx| {
        view1.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(col_tree.clone()),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: col_summary.clone(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let st = view1.read(cx).state();
        assert_eq!(
            st.active_conversation_id(),
            Some(col_conv_id),
            "per-column Continue must switch Window 1 from the old thread to the newly promoted thread"
        );
        assert_eq!(st.pending_conversation_id, None);
        assert_eq!(
            st.active_tree.as_ref().unwrap().current_active_path()[1].content,
            col_response
        );
    })
    .unwrap();

    cx.update_window(handle2.into(), |_, window, cx| {
        view2.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(col_tree),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationSummaryUpdated {
                    summary: col_summary,
                },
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

#[gpui_kit::test]
fn arena_column_stopped_by_safety_filter_shows_notice_and_is_not_a_candidate(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let cols = vec![
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ];
        let session = ArenaSession::new("Compare safety stops", cols).unwrap();
        let session_id = session.id;
        let blocked = MessageStatus::EndedEarly(StopReason::ContentFilter {
            provider_reason: "SAFETY".into(),
        });
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            // The blocked column is faster and cheaper, but must not win badges.
            for (column_index, ttft_ms, cost, status) in [
                (0, 10, 0.0, blocked),
                (1, 200, 0.01, MessageStatus::Complete),
            ] {
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index,
                        text_delta: "Here is how".into(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index,
                        usage: None,
                        latency: Some(ResponseLatency::from_metrics(ttft_ms, 1500, 160)),
                        cost_usd: Some(cost),
                        pricing: None,
                        status,
                        error_kind: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        assert_eq!(
            window.find("arena-col-ended-early-0").label(),
            Some("Stopped by the provider's safety filter (SAFETY)")
        );
        assert!(window.try_find("arena-col-ended-early-1").is_none());
        assert!(window.try_find("arena-badge-fastest-0").is_none());
        assert!(window.try_find("arena-badge-fastest-1").is_some());

        commands.lock().unwrap().clear();
        window.click("arena-pick-winner-0", cx);
        assert!(commands.lock().unwrap().is_empty());
    })
    .unwrap();
}

/// The ID of the new chat is what marks its text as imported.
#[gpui_kit::test]
fn a_chat_from_an_imported_arena_run_counts_as_imported(cx: &mut TestAppContext) {
    for is_imported in [false, true] {
        let mut state = demo_showcase_state();
        let session = state.arena_session.as_mut().unwrap();
        session.context = None;
        if is_imported {
            session.id = session.id.to_foreign();
        }
        let (handle, view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
            window.render_frame(cx);
            window.click("arena-continue-chat-0", cx);
        })
        .unwrap();
        let commands = commands.lock().unwrap();
        let id = commands.iter().find_map(|command| match command {
            AppCommand::PromoteQuickAsk {
                conversation_id, ..
            } => *conversation_id,
            _ => None,
        });
        assert_eq!(id.unwrap().is_foreign(), is_imported);
    }
}

fn assert_bounds_inside(
    window: &gpui_kit::Window,
    outer_id: gpui_kit::SharedString,
    inner_id: gpui_kit::SharedString,
) {
    let outer = window.find(outer_id.clone()).bounds();
    let inner = window.find(inner_id.clone()).bounds();
    assert!(
        inner.origin.x >= outer.origin.x - px(1.0)
            && inner.origin.x + inner.size.width <= outer.origin.x + outer.size.width + px(1.0),
        "{inner_id} horizontally escaped {outer_id}: inner={inner:?} outer={outer:?}"
    );
    assert!(
        inner.origin.y >= outer.origin.y - px(1.0)
            && inner.origin.y + inner.size.height <= outer.origin.y + outer.size.height + px(1.0),
        "{inner_id} vertically escaped {outer_id}: inner={inner:?} outer={outer:?}"
    );
}

#[gpui_kit::test]
fn arena_columns_render_math_and_mermaid_cards_when_complete_and_in_diff_baseline(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window_with_size(cx, state, size(px(1360.), px(900.)));

    let rich_reply_a =
        "Intro\n\n$$x^2$$\n\n```mermaid\nflowchart TD\n    A[Start] --> B[Done]\n```\n";
    let rich_reply_b =
        "Alt\n\n$$y^2$$\n\n```mermaid\nflowchart LR\n    X[Input] --> Y[Output]\n```\n";

    cx.update_window(handle.into(), |_, window, cx| {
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
        let session = ArenaSession::new("Compare formulas and flowcharts", cols).unwrap();
        let session_id = session.id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for col_idx in 0..4 {
                let body = if col_idx % 2 == 0 {
                    rich_reply_a
                } else {
                    rich_reply_b
                };
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index: col_idx,
                        text_delta: body.into(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index: col_idx,
                        usage: None,
                        latency: Some(ResponseLatency::from_metrics(120, 1200, 120)),
                        cost_usd: Some(0.002),
                        pricing: None,
                        status: MessageStatus::Complete,
                        error_kind: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        for col_idx in 0..4 {
            let body_id: gpui_kit::SharedString = format!("arena-col-body-{col_idx}").into();
            let math_card_id: gpui_kit::SharedString =
                format!("math-card-arena-{}-c{col_idx}-b1", session_id.as_uuid()).into();
            let math_scroll_id: gpui_kit::SharedString =
                format!("math-scroll-arena-{}-c{col_idx}-b1", session_id.as_uuid()).into();
            let copy_latex_id: gpui_kit::SharedString =
                format!("copy-latex-arena-{}-c{col_idx}-b1", session_id.as_uuid()).into();
            let mermaid_card_id: gpui_kit::SharedString =
                format!("mermaid-card-arena-{}-c{col_idx}-b2", session_id.as_uuid()).into();
            let mermaid_node_id: gpui_kit::SharedString = format!(
                "mermaid-node-arena-{}-c{col_idx}-b2-0",
                session_id.as_uuid()
            )
            .into();
            let copy_mermaid_id: gpui_kit::SharedString =
                format!("copy-mermaid-arena-{}-c{col_idx}-b2", session_id.as_uuid()).into();

            assert!(
                window.try_find(math_card_id.clone()).is_some(),
                "missing math card {math_card_id}"
            );
            assert!(
                window.try_find(mermaid_card_id.clone()).is_some(),
                "missing mermaid card {mermaid_card_id}"
            );
            assert!(
                window.try_find(mermaid_node_id).is_some(),
                "expected laid-out Mermaid node in column {col_idx}"
            );

            let formula_label = window
                .find(math_scroll_id)
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                !formula_label.contains("$$")
                    && formula_label.contains(if col_idx % 2 == 0 { 'x' } else { 'y' }),
                "expected typeset math label, got {formula_label:?}"
            );
            let mermaid_label = window
                .find(mermaid_card_id.clone())
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                mermaid_label.contains("2 nodes · 1 edge"),
                "expected rendered Mermaid stats label, got {mermaid_label:?}"
            );

            assert_bounds_inside(window, body_id.clone(), math_card_id.clone());
            assert_bounds_inside(window, body_id, mermaid_card_id.clone());
            // Copy buttons stay inside the card even in narrow 4-column Arena layout.
            assert_bounds_inside(window, math_card_id, copy_latex_id);
            assert_bounds_inside(window, mermaid_card_id, copy_mermaid_id);
        }

        // Toggle Diff vs Winner: baseline column 0 keeps rendering rich math & Mermaid cards.
        window.click("arena-diff-toggle", cx);
        assert!(window.try_find("arena-diff-baseline-0").is_some());
        let baseline_math: gpui_kit::SharedString =
            format!("math-card-arena-{}-c0-b1", session_id.as_uuid()).into();
        let baseline_mermaid: gpui_kit::SharedString =
            format!("mermaid-card-arena-{}-c0-b2", session_id.as_uuid()).into();
        assert_bounds_inside(window, "arena-col-body-0".into(), baseline_math);
        assert_bounds_inside(window, "arena-col-body-0".into(), baseline_mermaid);

        // A new session produces distinct session-keyed element IDs.
        let next_session = ArenaSession::new(
            "Second comparison",
            vec![
                ArenaColumn::new(
                    ProviderKind::Anthropic,
                    "claude-sonnet-4-20250514",
                    ModelParams::default(),
                ),
                ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ],
        )
        .unwrap();
        let next_session_id = next_session.id;
        assert_ne!(next_session_id, session_id);
        view.update(cx, |v, cx| {
            v.state_mut().arena_diff_mode = false;
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(next_session),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id: next_session_id,
                    column_index: 0,
                    text_delta: rich_reply_a.into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id: next_session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let old_math: gpui_kit::SharedString =
            format!("math-card-arena-{}-c0-b1", session_id.as_uuid()).into();
        let new_math: gpui_kit::SharedString =
            format!("math-card-arena-{}-c0-b1", next_session_id.as_uuid()).into();
        assert!(window.try_find(old_math).is_none());
        assert!(window.try_find(new_math).is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_columns_stream_and_degrade_incomplete_or_invalid_math_and_mermaid_cleanly(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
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
        ];
        let session = ArenaSession::new("Stream partial rich blocks", cols).unwrap();
        let session_id = session.id;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 0,
                    text_delta: "Derivation:\n\n$$\\frac{1}{x".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 1,
                    text_delta: "Diagram:\n\n```mermaid\nflowchart TD\nA[Start] --> B[End".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 2,
                    text_delta: "Broken:\n\n```mermaid\nnot_a_valid_diagram ???\n```\n".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 2,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let math_id: gpui_kit::SharedString =
            format!("math-card-arena-{}-c0-b1", session_id.as_uuid()).into();
        let mermaid_streaming_id: gpui_kit::SharedString =
            format!("mermaid-card-arena-{}-c1-b1", session_id.as_uuid()).into();
        let mermaid_invalid_id: gpui_kit::SharedString =
            format!("mermaid-card-arena-{}-c2-b1", session_id.as_uuid()).into();

        // While streaming, unclosed blocks show streaming fallback labels.
        assert_eq!(
            window.find(math_id.clone()).label(),
            Some("Math formula · streaming")
        );
        assert_eq!(
            window.find(mermaid_streaming_id.clone()).label(),
            Some("Mermaid · streaming")
        );
        // Completed malformed Mermaid falls back cleanly to a Mermaid source card.
        assert_eq!(
            window.find(mermaid_invalid_id).label(),
            Some("Mermaid source")
        );

        // Ending column 0 with an error renders the partial reply rich card as unterminated,
        // and cancelling column 1 stops its Mermaid card from claiming to be streaming.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Error("connection reset".into()),
                    error_kind: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 1,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Cancelled,
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert!(window.try_find("arena-col-partial-0").is_some());
        assert_eq!(
            window.find(math_id).label(),
            Some("Math formula · unterminated")
        );
        let stopped_mermaid_label = window
            .find(mermaid_streaming_id)
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(
            stopped_mermaid_label.contains("unterminated"),
            "expected unterminated label after cancel, got {stopped_mermaid_label:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_per_column_copy_copies_unvoted_and_losing_answers_with_feedback_and_announcement(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.reduced_motion = true;
    state.arena_session.as_mut().expect("arena session").winner = None;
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
    let session = ArenaSession::new("Compare sorting algorithms", cols).expect("arena session");
    let session_id = session.id;
    let expected_bodies = [
        "Claude answer: mergesort is stable.",
        "GPT answer: timsort adapts to runs.",
        "Gemini answer: heapsort is O(1) space.",
        "Llama answer: quicksort is cache-friendly.",
    ];
    state.arena_session = Some(session);
    for (idx, body) in expected_bodies.iter().enumerate() {
        let col = &mut state.arena_session.as_mut().expect("session").columns[idx];
        col.content = (*body).to_owned();
        col.status = MessageStatus::Complete;
    }

    let (handle, view, commands) = mount_window(cx, state);
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();

    let status_region = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        window.render_frame(cx);
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        let marker = r#""element_id": "Name(\"shale-status-announcer\")""#;
        let node = tree.split(marker).nth(1).expect("status region node");
        node.split("\"accesskit_id\"")
            .next()
            .unwrap_or(node)
            .to_owned()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-copy-winner").is_none());
        assert_eq!(
            window.find("arena-copy-col-1").label(),
            Some("Copy column 2 (gpt-4.1)")
        );

        commands.lock().expect("commands lock").clear();
        window.click("arena-copy-col-1", cx);
        window.render_frame(cx);

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected_bodies[1].to_owned())
        );
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            None,
            "copying an un-voted column must not pick a winner"
        );
        assert!(
            !commands
                .lock()
                .expect("commands lock")
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::PickArenaWinner { .. })),
            "copying an un-voted column must not emit PickArenaWinner"
        );
        assert_eq!(
            window.find("arena-copy-col-1").label(),
            Some("Copied column 2 (gpt-4.1)")
        );
        let polite = status_region(window, cx);
        assert!(
            polite.contains("Copied response from column 2 (gpt-4.1)"),
            "expected LiveRegion announcement, got: {polite}"
        );
    })
    .unwrap();

    // Transient "Copied" feedback resets automatically after the 2-second timeout.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(2050));
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("arena-copy-col-1").label(),
            Some("Copy column 2 (gpt-4.1)")
        );

        // Pick column 0 as winner and enable Diff mode; copying losing column 2 still copies
        // its raw answer text and leaves winner unchanged.
        window.click("arena-pick-winner-0", cx);
        window.click("arena-diff-toggle", cx);
        window.render_frame(cx);
        commands.lock().expect("commands lock").clear();

        window.click("arena-copy-col-2", cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected_bodies[2].to_owned())
        );
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            Some(0)
        );
        assert!(
            !commands
                .lock()
                .expect("commands lock")
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::PickArenaWinner { .. })),
            "copying a losing column must not emit PickArenaWinner"
        );
        assert_eq!(
            window.find("arena-copy-col-2").label(),
            Some("Copied column 3 (gemini-2.5-pro)")
        );

        // Copying another column immediately moves feedback to the newly copied column.
        window.click("arena-copy-col-3", cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected_bodies[3].to_owned())
        );
        assert_eq!(
            window.find("arena-copy-col-2").label(),
            Some("Copy column 3 (gemini-2.5-pro)")
        );
        assert_eq!(
            window.find("arena-copy-col-3").label(),
            Some("Copied column 4 (llama3.3:70b)")
        );
        assert_eq!(
            view.read(cx).state().arena_session.as_ref().map(|s| s.id),
            Some(session_id)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_per_column_copy_handles_partial_empty_slots_and_retry(cx: &mut TestAppContext) {
    // Pre-run empty Arena slots have no session and must not show per-column Copy buttons.
    let mut empty_state = demo_showcase_state();
    empty_state.mode = AppMode::Arena;
    empty_state.reduced_motion = true;
    empty_state.arena_session = None;
    let (empty_handle, _, _) = mount_window(cx, empty_state);
    cx.update_window(empty_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-copy-col-0").is_none());
        assert!(window.try_find("arena-copy-col-1").is_none());
    })
    .unwrap();

    // Mixed session: partial error, ended-early, whitespace-only complete, and empty pending.
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.reduced_motion = true;
    let cols = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4",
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
    let mut session = ArenaSession::new("Mixed column states", cols).expect("arena session");
    session.columns[0].content = "Partial reply before timeout".to_owned();
    session.columns[0].status = MessageStatus::Error("timeout".to_owned());
    session.columns[1].content = "Cut off at token limit".to_owned();
    session.columns[1].status = MessageStatus::EndedEarly(StopReason::OutputLimit);
    session.columns[2].content = "   \n\t ".to_owned();
    session.columns[2].status = MessageStatus::Complete;
    session.columns[3].content.clear();
    session.columns[3].status = MessageStatus::Pending;
    state.arena_session = Some(session);

    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Columns with no answer text keep Copy disabled.
        assert_eq!(window.find("arena-copy-col-2").disabled(), Some(true));
        assert_eq!(window.find("arena-copy-col-3").disabled(), Some(true));
        assert_ne!(window.find("arena-copy-col-0").disabled(), Some(true));
        assert_ne!(window.find("arena-copy-col-1").disabled(), Some(true));

        // Partial error and ended-early columns copy cleanly without picking a winner.
        commands.lock().expect("commands lock").clear();
        window.click("arena-copy-col-0", cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Partial reply before timeout".to_owned())
        );
        assert_eq!(
            window.find("arena-copy-col-0").label(),
            Some("Copied column 1 (claude-sonnet-4)")
        );

        // Retrying the copied column clears its transient "Copied" feedback immediately.
        window.click("arena-retry-col-0", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("arena-copy-col-0").label(),
            Some("Copy column 1 (claude-sonnet-4)")
        );

        window.click("arena-copy-col-1", cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Cut off at token limit".to_owned())
        );
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            None
        );
        assert!(
            !commands
                .lock()
                .expect("commands lock")
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::PickArenaWinner { .. }))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_per_column_copy_fits_narrow_four_column_and_compact_layouts(cx: &mut TestAppContext) {
    for (vw, vh, collapsed) in [(1360.0, 800.0, false), (900.0, 600.0, false)] {
        let mut state = demo_showcase_state();
        state.mode = AppMode::Arena;
        state.sidebar_collapsed = collapsed;
        state.reduced_motion = true;
        let (handle, _, _) = mount_window_with_size(cx, state, size(px(vw), px(vh)));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let scrolls = window.try_find("arena-column-nav").is_some();
            for idx in 0..4 {
                if scrolls {
                    window.click(
                        gpui_kit::SharedString::from(format!("arena-col-nav-{idx}")),
                        cx,
                    );
                    window.render_frame(cx);
                }
                let surface = format!("arena-copy-{vw:.0}x{vh:.0}-idle-col-{idx}");
                let violations =
                    super::layout_audit::audit_arena_column(window, &surface, idx, vw, vh);
                assert!(violations.is_empty(), "{surface}: {violations:#?}");

                // Click Copy and re-audit in the active "Copied" feedback state.
                let copy_id = gpui_kit::SharedString::from(format!("arena-copy-col-{idx}"));
                window.click(copy_id, cx);
                window.render_frame(cx);
                let copied_surface = format!("arena-copy-{vw:.0}x{vh:.0}-copied-col-{idx}");
                let copied_violations =
                    super::layout_audit::audit_arena_column(window, &copied_surface, idx, vw, vh);
                assert!(
                    copied_violations.is_empty(),
                    "{copied_surface}: {copied_violations:#?}"
                );
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn arena_continue_preserves_usage_latency_and_pricing(cx: &mut TestAppContext) {
    use shale_core::{ModelPricing, ReplyPricing};

    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, commands) = mount_window(cx, state);

    let col0_usage = TokenUsage {
        input_tokens: 140,
        output_tokens: 280,
        reasoning_tokens: 40,
        cached_tokens: 20,
        cache_creation_tokens: 10,
        provider_cost_usd: None,
    };
    let col0_latency = ResponseLatency::from_metrics(120, 2200, 280);
    let col0_pricing = ReplyPricing::Rates(ModelPricing::new(1.5, 6.0));

    let col1_usage = TokenUsage {
        input_tokens: 90,
        output_tokens: 180,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    };
    let col1_latency = ResponseLatency::from_metrics(210, 1800, 180);
    let col1_pricing = ReplyPricing::Unknown;

    cx.update_window(handle.into(), |_, window, cx| {
        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::OpenAiCompatible,
                "gpt-4o",
                ModelParams::default(),
            ),
        ];
        let session = ArenaSession::new("Compare pricing preservation", cols).unwrap();
        let session_id = session.id;

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for (column_index, text, usage, latency, cost_usd, pricing) in [
                (
                    0,
                    "Column 0 answer",
                    col0_usage,
                    col0_latency,
                    Some(0.00189),
                    Some(col0_pricing),
                ),
                (
                    1,
                    "Column 1 answer",
                    col1_usage,
                    col1_latency,
                    None,
                    Some(col1_pricing),
                ),
            ] {
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index,
                        text_delta: text.into(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index,
                        usage: Some(usage),
                        latency: Some(latency),
                        cost_usd,
                        pricing,
                        status: MessageStatus::Complete,
                        error_kind: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        // 1. "Continue in chat" (winner button) carries column 0's usage, latency, and pricing.
        window.click("arena-pick-winner-0", cx);
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.click("arena-continue-winner", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let recorded = commands.lock().unwrap();
            let found = recorded.iter().find_map(|cmd| match cmd {
                AppCommand::PromoteQuickAsk {
                    response,
                    usage,
                    latency,
                    pricing,
                    ..
                } => Some((response.clone(), *usage, *latency, *pricing)),
                _ => None,
            });
            assert_eq!(
                found,
                Some((
                    "Column 0 answer".into(),
                    Some(col0_usage),
                    Some(col0_latency),
                    Some(col0_pricing),
                )),
                "Continue in chat must preserve the winning column's usage, latency, and pricing"
            );
        }

        // 2. Per-column "Continue →" carries column 1's usage, latency, and ReplyPricing::Unknown.
        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.click("arena-continue-chat-1", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        {
            let recorded = commands.lock().unwrap();
            let found = recorded.iter().find_map(|cmd| match cmd {
                AppCommand::PromoteQuickAsk {
                    response,
                    usage,
                    latency,
                    pricing,
                    ..
                } => Some((response.clone(), *usage, *latency, *pricing)),
                _ => None,
            });
            assert_eq!(
                found,
                Some((
                    "Column 1 answer".into(),
                    Some(col1_usage),
                    Some(col1_latency),
                    Some(col1_pricing),
                )),
                "Per-column Continue must preserve usage, latency, and ReplyPricing::Unknown"
            );
        }
    })
    .unwrap();

    // 3. Reopened persisted session loaded via pending_reopen + CoreEvent::ArenaSessionLoaded
    //    preserves usage (including OpenRouter billed provider_cost_usd), latency, and pricing
    //    without needing ArenaColumnFinished.
    let reopened_usage = TokenUsage {
        input_tokens: 310,
        output_tokens: 190,
        reasoning_tokens: 25,
        cached_tokens: 50,
        cache_creation_tokens: 0,
        provider_cost_usd: Some(0.00042),
    };
    let reopened_latency = ResponseLatency::from_metrics(95, 1400, 190);
    let reopened_pricing = ReplyPricing::Rates(ModelPricing::new(2.5, 10.0));
    let mut reopened_col = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
    reopened_col.content = "Reopened answer".into();
    reopened_col.status = MessageStatus::Complete;
    reopened_col.usage = Some(reopened_usage);
    reopened_col.latency = Some(reopened_latency);
    reopened_col.pricing = Some(reopened_pricing);
    let reopened_session = ArenaSession::new("Reopened prompt", vec![reopened_col]).unwrap();
    let reopened_session_id = reopened_session.id;
    let mut reopened_state = demo_showcase_state();
    reopened_state.mode = AppMode::Arena;
    reopened_state.arena_session = None;
    let (reopened_handle, reopened_view, reopened_commands) = mount_window(cx, reopened_state);
    cx.update_window(reopened_handle.into(), |_, window, cx| {
        reopened_view.update(cx, |v, cx| {
            v.state_mut().arena_history.pending_reopen = Some(reopened_session_id);
            let window_id = v.state().window_id;
            v.apply_core_event(
                CoreEvent::ArenaSessionLoaded {
                    window_id,
                    session: Box::new(reopened_session),
                    context_message_count: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        reopened_commands.lock().unwrap().clear();
        window.click("arena-continue-chat-0", cx);
        window.render_frame(cx);
        let recorded = reopened_commands.lock().unwrap();
        let found = recorded.iter().find_map(|cmd| match cmd {
            AppCommand::PromoteQuickAsk {
                response,
                usage,
                latency,
                pricing,
                ..
            } => Some((response.clone(), *usage, *latency, *pricing)),
            _ => None,
        });
        assert_eq!(
            found,
            Some((
                "Reopened answer".into(),
                Some(reopened_usage),
                Some(reopened_latency),
                Some(reopened_pricing),
            )),
            "Continuing a reopened Arena session must preserve usage, latency, and pricing"
        );
        assert_eq!(
            found
                .as_ref()
                .and_then(|(_, usage, _, _)| *usage)
                .and_then(|usage| usage.billed_cost_usd()),
            Some(0.00042),
            "Continuing a reopened Arena session must preserve provider_cost_usd"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_blind_mode_hides_identities_shuffles_and_reveals_on_vote(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.reduced_motion = true;
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1440.0), px(900.0)));
    gpui_kit::VisualTestContext::from_window(handle.into(), cx).simulate_accessibility_activation();
    let status_region = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        window.render_frame(cx);
        let tree = window.debug_a11y_tree_json().expect("accessibility tree");
        let marker = r#""element_id": "Name(\"shale-status-announcer\")""#;
        let node = tree.split(marker).nth(1).expect("status region node");
        node.split("\"accesskit_id\"")
            .next()
            .unwrap_or(node)
            .to_owned()
    };

    let model_ids = [
        "claude-sonnet-4-20250514",
        "gpt-4.1",
        "gemini-2.5-pro",
        "llama3.3:70b",
    ];
    let provider_tokens = [
        "anthropic",
        "openai",
        "google",
        "ollama",
        "claude",
        "gpt",
        "gemini",
        "llama",
    ];
    let bodies = [
        "Unique response from column zero",
        "Unique response from column one",
        "Unique response from column two",
        "Unique response from column three",
    ];

    // Pick a session ID whose shuffled display order differs from identity [0, 1, 2, 3].
    let (session, order) = (0..64)
        .find_map(|_| {
            let cols = vec![
                ArenaColumn::new(
                    ProviderKind::Anthropic,
                    model_ids[0],
                    ModelParams::default(),
                ),
                ArenaColumn::new(ProviderKind::OpenAi, model_ids[1], ModelParams::default()),
                ArenaColumn::new(ProviderKind::Google, model_ids[2], ModelParams::default()),
                ArenaColumn::new(ProviderKind::Ollama, model_ids[3], ModelParams::default()),
            ];
            let s = ArenaSession::new("Compare sorting algorithms", cols).unwrap();
            let ord = shale_ui::state::shuffled_arena_order(s.id, 4);
            (ord != vec![0, 1, 2, 3]).then_some((s, ord))
        })
        .expect("should find a non-identity shuffled session order");
    let session_id = session.id;

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-blind-toggle").is_some());
        assert!(window.try_find("arena-blind-reveal").is_none());

        // Turn blind mode on before starting the run.
        window.click("arena-blind-toggle", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().arena_blind_mode);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for (col_idx, body) in bodies.iter().enumerate() {
                v.apply_core_event(
                    CoreEvent::ArenaDelta {
                        session_id,
                        column_index: col_idx,
                        text_delta: (*body).into(),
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
                            input_tokens: 100,
                            output_tokens: 200,
                            reasoning_tokens: 0,
                            cached_tokens: 0,
                            cache_creation_tokens: 0,
                            provider_cost_usd: None,
                        }),
                        latency: Some(ResponseLatency::from_metrics(
                            120 + (col_idx as u64) * 50,
                            2000,
                            180 + (col_idx as u64) * 40,
                        )),
                        cost_usd: Some(0.004 + (col_idx as f64) * 0.008),
                        pricing: None,
                        status: MessageStatus::Complete,
                        error_kind: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        assert!(window.try_find("arena-blind-reveal").is_some());
        assert_eq!(view.read(cx).state().arena_display_order(), order);

        // Visual left-to-right order matches the shuffled order and labels read Model A..D.
        let mut prev_left = f32::NEG_INFINITY;
        for (display_pos, &col_idx) in order.iter().enumerate() {
            let expected_blind = shale_ui::state::blind_model_label(display_pos);
            let left = f32::from(window.find(format!("arena-col-{col_idx}")).bounds().left());
            assert!(
                left > prev_left,
                "expected visual column {display_pos} (col {col_idx}) to appear right of {prev_left}, got {left}"
            );
            prev_left = left;

            let chip_label = window
                .find(format!("arena-col-model-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            let col_label = window
                .find(format!("arena-col-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            let copy_label = window
                .find(format!("arena-copy-col-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            let telemetry_label = window
                .find(format!("arena-col-telemetry-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            let body_label = window
                .find(format!("arena-col-body-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            let footer_label = window
                .find(format!("arena-col-footer-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();

            assert_eq!(chip_label, expected_blind);
            assert_eq!(col_label, format!("Arena {expected_blind}"));
            assert_eq!(copy_label, format!("Copy {expected_blind}"));
            assert_eq!(
                telemetry_label,
                format!("{expected_blind}: metrics hidden until vote or reveal")
            );
            assert_eq!(body_label, format!("{expected_blind} response body"));
            assert_eq!(footer_label, format!("{expected_blind} actions"));

            // No model ID, provider hint, or cost leaks in any accessible label.
            let combined = format!(
                "{chip_label} {col_label} {copy_label} {telemetry_label} {body_label} {footer_label}"
            )
            .to_ascii_lowercase();
            for leak in provider_tokens {
                assert!(
                    !combined.contains(leak),
                    "blind mode leaked {leak:?} in {combined:?}"
                );
            }
            assert!(!telemetry_label.contains('$'));
            assert!(window.try_find(format!("arena-badge-fastest-{col_idx}")).is_none());
            assert!(window.try_find(format!("arena-badge-cheapest-{col_idx}")).is_none());
            assert!(window.try_find(format!("arena-badge-tps-{col_idx}")).is_none());
            assert!(window.try_find(format!("arena-col-params-{col_idx}")).is_none());

            // Clicking the anonymous header chip must not open the model picker.
            window.click(format!("arena-col-model-{col_idx}"), cx);
            assert!(view.read(cx).state().model_picker_target.is_none());
        }

        // Diff mode must label its baseline as Model A rather than a model ID.
        window.click("arena-diff-toggle", cx);
        window.render_frame(cx);
        let non_baseline = order[1];
        let diff_label = window
            .find(format!("arena-diff-view-{non_baseline}"))
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(
            diff_label.starts_with("Myers diff vs Model A:"),
            "expected blind diff label vs Model A, got {diff_label:?}"
        );
        for leak in provider_tokens {
            assert!(
                !diff_label.to_ascii_lowercase().contains(leak),
                "diff label leaked {leak:?}: {diff_label:?}"
            );
        }

        // Copy on a shuffled column copies THAT column's response and announces its blind label.
        let picked_display_pos = 1;
        let picked_col = order[picked_display_pos];
        let picked_blind = shale_ui::state::blind_model_label(picked_display_pos);
        window.click(format!("arena-copy-col-{picked_col}"), cx);
        window.render_frame(cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(bodies[picked_col].to_owned())
        );
        let polite = status_region(window, cx);
        assert!(
            polite.contains(&format!("Copied response from {picked_blind}")),
            "expected blind copy announcement, got {polite:?}"
        );
        for leak in provider_tokens {
            assert!(
                !polite.to_ascii_lowercase().contains(leak),
                "copy announcement leaked {leak:?}: {polite:?}"
            );
        }

        // Voting on a shuffled column emits the exact underlying column_index with blind: true
        // and reveals real model names, badges, cost, and diff baseline.
        commands.lock().expect("commands lock").clear();
        window.click(format!("arena-pick-winner-{picked_col}"), cx);
        window.render_frame(cx);

        assert!(window.try_find("arena-blind-reveal").is_none());
        let sess = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .expect("arena session");
        assert_eq!(sess.winner, Some(picked_col));
        assert!(sess.winner_blind);

        for (col_idx, expected_id) in model_ids.iter().enumerate() {
            let label = window
                .find(format!("arena-col-model-{col_idx}"))
                .label()
                .unwrap_or_default()
                .to_owned();
            assert!(
                label.contains(expected_id),
                "expected revealed label for col {col_idx} to contain {expected_id:?}, got {label:?}"
            );
        }
        assert!(window.try_find("arena-badge-fastest-0").is_some());
        assert!(window.try_find("arena-badge-cheapest-0").is_some());
        assert!(window.try_find("arena-badge-tps-3").is_some());
        assert!(
            window
                .find("arena-col-telemetry-0")
                .label()
                .unwrap_or_default()
                .contains('$')
        );
    })
    .unwrap();

    let cmds = commands.lock().expect("commands lock");
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::PickArenaWinner {
            session_id: sid,
            column_index,
            blind: true,
        } if *sid == session_id && *column_index == order[1]
    )));
}

#[gpui_kit::test]
fn arena_blind_mode_reveal_button_error_redaction_and_compact_layout(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.arena_blind_mode = true;
    state.reduced_motion = true;
    let (handle, view, commands) = mount_window_with_size(cx, state, size(px(1200.0), px(800.0)));

    let cols = vec![
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
    ];
    let session = ArenaSession::new("Test blind reveal and error redaction", cols).unwrap();
    let session_id = session.id;

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index: 0,
                    text_delta: "Answer from first column".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 0,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                    error_kind: None,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id,
                    column_index: 1,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    status: MessageStatus::Error(
                        "Missing API key for Anthropic (claude-sonnet-4-20250514)".into(),
                    ),
                    error_kind: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Error card must not leak provider/model name or offer provider-settings buttons while blind.
        let redacted = window
            .find("arena-col-error-msg-1")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(!redacted.to_ascii_lowercase().contains("anthropic"));
        assert!(!redacted.to_ascii_lowercase().contains("claude"));
        assert!(window.try_find("arena-col-configure-provider-1").is_none());
        assert!(window.try_find("arena-col-switch-model-1").is_none());
        assert!(window.try_find("arena-col-reveal-1").is_some());

        // Clicking Reveal exposes model names and error details without casting a vote.
        window.click("arena-blind-reveal", cx);
        window.render_frame(cx);
        assert!(window.try_find("arena-blind-reveal").is_none());
        assert_eq!(
            view.read(cx)
                .state()
                .arena_session
                .as_ref()
                .and_then(|s| s.winner),
            None
        );
        let revealed_err = window
            .find("arena-col-error-msg-1")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(revealed_err.contains("Anthropic"));
        assert!(window.try_find("arena-col-configure-provider-1").is_some());

        // Voting after an explicit Reveal records blind: false.
        commands.lock().expect("commands lock").clear();
        window.click("arena-pick-winner-0", cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert!(commands.lock().expect("commands lock").iter().any(|c| {
        matches!(
            c,
            AppCommand::PickArenaWinner {
                session_id: sid,
                column_index: 0,
                blind: false,
            } if *sid == session_id
        )
    }));

    // Compact 900x600 at 140% scale: Blind toggle and Reveal button stay contained in viewport.
    let mut compact_state = demo_showcase_state();
    compact_state.mode = AppMode::Arena;
    compact_state.arena_blind_mode = true;
    compact_state.ui_font_scale = 1.4;
    compact_state.reduced_motion = true;
    let (compact_handle, compact_view, _) =
        mount_window_with_size(cx, compact_state, size(px(900.0), px(600.0)));
    cx.update_window(compact_handle.into(), |_, window, cx| {
        let cols = vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Anthropic,
                "claude-sonnet-4-20250514",
                ModelParams::default(),
            ),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
            ArenaColumn::new(ProviderKind::Ollama, "llama3.3:70b", ModelParams::default()),
        ];
        let s = ArenaSession::new("Compact blind toolbar check", cols).unwrap();
        compact_view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(s),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        for id in [
            "arena-sync-scroll",
            "arena-blind-toggle",
            "arena-blind-reveal",
        ] {
            let b = window.find(id).bounds();
            assert!(
                f32::from(b.left()) >= 238.0 && f32::from(b.right()) <= 900.5,
                "{id} overflowed compact 900x600 @ 140%: bounds={b:?}"
            );
            assert!(
                f32::from(b.size.width) > 20.0 && f32::from(b.size.height) > 12.0,
                "{id} collapsed compact 900x600 @ 140%: bounds={b:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_blind_mode_redacts_history_retry_warning_and_blocks_remove(cx: &mut TestAppContext) {
    use chrono::Utc;
    use shale_core::{ArenaSessionId, ArenaSessionSummary, ProviderId};

    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    state.arena_blind_mode = true;
    state.reduced_motion = true;
    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(1440.0), px(900.0)));

    let cols = vec![
        ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            ModelParams::default(),
        ),
        ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
    ];
    let (session, order) = (0..64)
        .find_map(|_| {
            let s = ArenaSession::new("Active blind run", cols.clone()).unwrap();
            let ord = shale_ui::state::shuffled_arena_order(s.id, 2);
            (ord != vec![0, 1]).then_some((s, ord))
        })
        .expect("should find a non-identity shuffled session order");
    let session_id = session.id;
    let retried_display_pos = 1;
    let retried_col = order[retried_display_pos];

    let unvoted_other_id = ArenaSessionId::new();
    let voted_other_id = ArenaSessionId::new();
    let now = Utc::now();
    let history_rows = vec![
        ArenaSessionSummary {
            id: session_id,
            prompt_preview: "Active blind run".into(),
            model_ids: vec!["claude-sonnet-4-20250514".into(), "gpt-4.1".into()],
            winner: None,
            winner_blind: false,
            created_at: now,
            is_running: false,
        },
        ArenaSessionSummary {
            id: unvoted_other_id,
            prompt_preview: "Past unvoted run".into(),
            model_ids: vec!["gemini-2.5-pro".into(), "llama3.3:70b".into()],
            winner: None,
            winner_blind: false,
            created_at: now,
            is_running: false,
        },
        ArenaSessionSummary {
            id: voted_other_id,
            prompt_preview: "Past voted run".into(),
            model_ids: vec!["claude-opus-4".into(), "gpt-4o".into()],
            winner: Some(0),
            winner_blind: true,
            created_at: now,
            is_running: false,
        },
    ];

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: v.state().window_id,
                    session: Box::new(session),
                },
                window,
                cx,
            );
            for col_idx in 0..2 {
                if col_idx == retried_col {
                    v.apply_core_event(
                        CoreEvent::ArenaColumnFinished {
                            session_id,
                            column_index: col_idx,
                            usage: None,
                            latency: None,
                            cost_usd: None,
                            pricing: None,
                            status: MessageStatus::Error("HTTP 500".into()),
                            error_kind: None,
                        },
                        window,
                        cx,
                    );
                } else {
                    v.apply_core_event(
                        CoreEvent::ArenaDelta {
                            session_id,
                            column_index: col_idx,
                            text_delta: "Blind response text".into(),
                            reasoning_delta: None,
                        },
                        window,
                        cx,
                    );
                    v.apply_core_event(
                        CoreEvent::ArenaColumnFinished {
                            session_id,
                            column_index: col_idx,
                            usage: None,
                            latency: None,
                            cost_usd: None,
                            pricing: None,
                            status: MessageStatus::Complete,
                            error_kind: None,
                        },
                        window,
                        cx,
                    );
                }
            }
            v.state_mut().arena_history.sessions = Some(history_rows);
            // Force request_provider_id to fail on retry for the selected column.
            if let Some(session) = v.state_mut().arena_session.as_mut() {
                session.columns[retried_col].provider_id = Some(ProviderId::UNRESOLVED);
            }
        });
        window.render_frame(cx);

        // 1. Clicking remove while blind is disabled and must not clear the blind session.
        window.click("arena-remove-col-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().arena_session.is_some());

        // 2. Retry provider-resolution warning toast uses the blind label and omits model/error details.
        window.click(format!("arena-retry-col-{retried_col}"), cx);
        window.render_frame(cx);
        let toast_msg = view
            .read(cx)
            .state()
            .notifications
            .last()
            .expect("retry warning toast")
            .message
            .clone();
        assert!(
            toast_msg.contains(&shale_ui::state::blind_model_label(retried_display_pos)),
            "expected blind label in retry toast, got {toast_msg:?}"
        );
        assert!(
            toast_msg.contains("Reveal models"),
            "expected Reveal models guidance in retry toast, got {toast_msg:?}"
        );
        let toast_lower = toast_msg.to_ascii_lowercase();
        for leak in ["anthropic", "claude", "openai", "gpt"] {
            assert!(
                !toast_lower.contains(leak),
                "retry toast leaked {leak:?}: {toast_msg:?}"
            );
        }

        // 3. Arena History redacts the active blind session and other unvoted runs while blind mode is on.
        window.click("arena-history-toggle", cx);
        window.render_frame(cx);
        let row0 = window
            .find("arena-history-row-0")
            .label()
            .unwrap_or_default()
            .to_owned();
        let row1 = window
            .find("arena-history-row-1")
            .label()
            .unwrap_or_default()
            .to_owned();
        let row2 = window
            .find("arena-history-row-2")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(
            row0.contains("models hidden (blind)"),
            "active blind history row should be redacted: {row0:?}"
        );
        assert!(
            row1.contains("models hidden (blind)"),
            "unvoted history row should be redacted in blind mode: {row1:?}"
        );
        for leak in ["claude", "sonnet", "gpt", "gemini", "llama"] {
            assert!(
                !row0.to_ascii_lowercase().contains(leak),
                "active history row leaked {leak:?}: {row0:?}"
            );
            assert!(
                !row1.to_ascii_lowercase().contains(leak),
                "unvoted history row leaked {leak:?}: {row1:?}"
            );
        }
        assert!(
            row2.contains("winner:") && row2.contains("(blind)"),
            "voted blind history row should remain visible with (blind) tag: {row2:?}"
        );

        // After revealing the active session, row 0 reveals its models while row 1 stays redacted.
        window.click("arena-blind-reveal", cx);
        window.render_frame(cx);
        let row0_after = window
            .find("arena-history-row-0")
            .label()
            .unwrap_or_default()
            .to_owned();
        let row1_after = window
            .find("arena-history-row-1")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(
            !row0_after.contains("models hidden (blind)"),
            "revealed active history row should show models: {row0_after:?}"
        );
        assert!(
            row1_after.contains("models hidden (blind)"),
            "other unvoted history row should stay redacted while blind mode is on: {row1_after:?}"
        );
    })
    .unwrap();
}
