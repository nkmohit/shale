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

        // Open the model picker from column 1 header and pick a different model.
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
        window.render_frame(cx);
        assert!(
            window.try_find("model-picker-popover").is_some(),
            "clicking arena-col-model-1 should open the model picker popover"
        );
        // Pick an option whose model differs from `before_model`.
        let options = view.read(cx).state().filtered_model_picker_options("");
        let target_idx = options
            .iter()
            .position(|o| o.model_id != before_model)
            .expect("at least one alternate model in catalog");
        window.click(
            gpui_kit::SharedString::from(format!("model-picker-option-{target_idx}")),
            cx,
        );
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());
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
                    latency: Some(ResponseLatency::from_metrics(10, 50, 500)),
                    cost_usd: Some(0.0),
                    status: MessageStatus::Error(auth_error.into()),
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
                    status: MessageStatus::Error(timeout_error.into()),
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
                    }),
                    latency: Some(ResponseLatency::from_metrics(180, 1500, 160)),
                    cost_usd: Some(0.005),
                    status: MessageStatus::Complete,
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
                    status: MessageStatus::Complete,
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
            Some(partial_text)
        );
        assert!(window.try_find("arena-col-error-1").is_some());
        assert_eq!(
            window.find("arena-col-error-msg-1").label(),
            Some(timeout_error)
        );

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
                    status: MessageStatus::Complete,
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
                        status,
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
