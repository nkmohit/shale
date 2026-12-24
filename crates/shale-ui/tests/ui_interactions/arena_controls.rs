use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn mode_scoped_stop_dispatches_per_mode_and_arena_stop_button_works(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();

    // Add a streaming assistant message to the active Chat conversation so both Chat
    // and Arena have in-progress streams simultaneously.
    let (chat_conv_id, chat_streaming_msg_id) = {
        let tree = state
            .active_tree
            .as_mut()
            .expect("demo state has active conversation");
        let conv_id = tree.conversation().id;
        let parent_id = tree.current_active_path().last().map(|m| m.id);
        let streaming_msg = Message::assistant(
            conv_id,
            parent_id,
            ProviderKind::Anthropic,
            "claude-sonnet-5-5",
            "Streaming reply...",
            MessageStatus::Streaming,
        );
        let msg_id = streaming_msg.id;
        tree.insert_message(streaming_msg)
            .expect("insert streaming message");
        (conv_id, msg_id)
    };
    let arena_session_id = state
        .arena_session
        .as_ref()
        .expect("demo state has streaming arena session")
        .id;

    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1) In Chat mode, Cmd-. stops ONLY the active conversation stream, never Arena.
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        let chat_cmds: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(chat_cmds.len(), 1);
        assert!(matches!(
            chat_cmds[0],
            AppCommand::StopGeneration {
                conversation_id,
                message_id: Some(msg_id),
            } if conversation_id == chat_conv_id && msg_id == chat_streaming_msg_id
        ));

        // 2) Switch to Arena mode: Stop button must be visible while columns stream.
        window.click("mode-arena", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(
            window.try_find("arena-stop-btn").is_some(),
            "Arena Stop button should render while at least one column is streaming"
        );

        // Cmd-. in Arena stops ONLY the active Arena session, NOT the hidden Chat stream.
        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        let arena_key_cmds: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(arena_key_cmds.len(), 1);
        assert!(matches!(
            arena_key_cmds[0],
            AppCommand::StopArena { session_id } if session_id == arena_session_id
        ));

        // Clicking the Arena Stop button emits StopArena for the active session.
        window.click("arena-stop-btn", cx);
        let arena_btn_cmds: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(arena_btn_cmds.len(), 1);
        assert!(matches!(
            arena_btn_cmds[0],
            AppCommand::StopArena { session_id } if session_id == arena_session_id
        ));

        // 3) Quick Ask overlay over Arena: Cmd-. and Escape dismiss must not cancel Chat or Arena,
        // and Escape must return to Arena rather than jumping to Chat.
        window.click("titlebar-quick-ask", cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        assert!(
            cmds.lock().unwrap().is_empty(),
            "Cmd-. in Quick Ask must not cancel hidden Chat or Arena"
        );
        window.press("escape", cx);
        assert!(!view.read(cx).state().quick_ask_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert!(
            cmds.lock().unwrap().is_empty(),
            "dismissing Quick Ask must not cancel unrelated sessions"
        );

        // 4) Settings mode: Cmd-. must not cancel hidden Chat or Arena.
        window.click("sidebar-settings", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        assert!(
            cmds.lock().unwrap().is_empty(),
            "Cmd-. in Settings must not cancel hidden Chat or Arena"
        );

        // 5) Once all Arena columns finish, the Stop button disappears and Cmd-. is a no-op.
        window.click("mode-arena", cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnFinished {
                    session_id: arena_session_id,
                    column_index: 3,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window.try_find("arena-stop-btn").is_none(),
            "Arena Stop button should hide once no columns are streaming"
        );
        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        assert!(
            cmds.lock().unwrap().is_empty(),
            "Cmd-. in Arena with no streaming columns should emit no command"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_stop_works_when_no_conversation_is_open(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    let col = ArenaColumn::new(
        ProviderKind::Anthropic,
        "claude-sonnet-5-5",
        ModelParams::default(),
    );
    let session =
        ArenaSession::new("Fresh install Arena prompt", vec![col]).expect("valid arena session");
    let session_id = session.id;
    state.arena_session = Some(session);
    assert!(state.active_tree.is_none());

    let (handle, _, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-stop-btn").is_some());

        cmds.lock().unwrap().clear();
        window.press(&mod_shortcut("."), cx);
        let key_cmds: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(key_cmds.len(), 1);
        assert!(matches!(
            key_cmds[0],
            AppCommand::StopArena { session_id: sid } if sid == session_id
        ));

        window.click("arena-stop-btn", cx);
        let btn_cmds: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(btn_cmds.len(), 1);
        assert!(matches!(
            btn_cmds[0],
            AppCommand::StopArena { session_id: sid } if sid == session_id
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_empty_slots_choose_add_remove_and_run_selected_targets(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let anthropic_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::Anthropic)
        .map(|p| p.id)
        .expect("Anthropic provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::Anthropic],
        configured_provider_ids: vec![anthropic_id],
        session_only_provider_ids: Vec::new(),
    });
    let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
        runtimes: vec![shale_core::DiscoveredRuntimeSummary {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            online: true,
            models: vec![shale_core::ModelInfo {
                id: "qwen2.5-coder:32b".into(),
                display_name: "Qwen 2.5 Coder 32B".into(),
                provider_kind: ProviderKind::Ollama,
                context_window: 32_768,
                max_output_tokens: 4_096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                supports_image_output: false,
                pricing: None,
            }],
            detected_server: Some("Ollama".into()),
        }],
    });
    state.mode = AppMode::Arena;
    state.arena_session = None;

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Pre-session Arena starts with the 2 configured/online providers (Anthropic + Ollama),
        // NOT 4 hardcoded providers.
        assert_eq!(view.read(cx).state().arena_slots.len(), 2);
        assert!(window.try_find("arena-slot-choose-0").is_some());
        assert!(window.try_find("arena-slot-choose-1").is_some());
        assert!(window.try_find("arena-slot-choose-2").is_none());

        // Clicking empty-state "Choose model" on slot 1 opens the model picker for slot 1.
        window.click("arena-slot-choose-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());

        let search_input = view.read(cx).model_picker_input().clone();
        search_input.update(cx, |s, cx| s.set_value("gemini", window, cx));
        window.render_frame(cx);
        window.click("model-picker-option-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());
        assert_eq!(
            view.read(cx).state().arena_slots[1].provider_kind,
            ProviderKind::Google
        );

        // Add a 3rd column via "Add model" (pre-session), then remove it back to 2.
        window.click("arena-add-column", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().arena_slots.len(), 3);
        assert_ne!(view.read(cx).state().arena_slots[2].model_id, "o4-mini");

        window.click("arena-remove-col-2", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().arena_slots.len(), 2);

        // Trying to remove below minimum 2 is a no-op.
        window.click("arena-remove-col-0", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().arena_slots.len(), 2);

        // Slot 1 now targets Google, which needs its own key before Run is allowed.
        view.update(cx, |v, cx| {
            let providers = v.state().providers.clone();
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers,
                    configured_keys: vec![ProviderKind::Anthropic, ProviderKind::Google],
                    configured_provider_ids: vec![anthropic_id],
                    session_only_provider_ids: Vec::new(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Type an Arena prompt and click Run -> emits RunArena with the exact 2 selected slots.
        let expected_slots = view.read(cx).state().arena_slots.clone();
        let arena_input = view.read(cx).arena_composer_input().clone();
        arena_input.update(cx, |s, cx| {
            s.set_value("Compare error handling in Rust vs Go", window, cx)
        });
        window.render_frame(cx);
        window.click("arena-run-btn", cx);
        window.render_frame(cx);

        let recorded = commands.lock().unwrap();
        let run_targets = recorded.iter().find_map(|c| match c {
            AppCommand::RunArena {
                prompt, targets, ..
            } if prompt == "Compare error handling in Rust vs Go" => Some(targets.clone()),
            _ => None,
        });
        let run_targets = run_targets.expect("RunArena command must be emitted");
        assert_eq!(run_targets.len(), 2);
        assert_eq!(
            run_targets[0].provider_kind,
            expected_slots[0].provider_kind
        );
        assert_eq!(run_targets[0].model_id, expected_slots[0].model_id);
        assert_eq!(
            run_targets[1].provider_kind,
            expected_slots[1].provider_kind
        );
        assert_eq!(run_targets[1].model_id, expected_slots[1].model_id);
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_streaming_blocks_slot_edits_and_completed_remove_resets_session(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let columns = vec![
        shale_core::ArenaColumn::new(
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            shale_core::ModelParams::default(),
        ),
        shale_core::ArenaColumn::new(
            ProviderKind::OpenAi,
            "gpt-4.1",
            shale_core::ModelParams::default(),
        ),
        shale_core::ArenaColumn::new(
            ProviderKind::Google,
            "gemini-2.5-pro",
            shale_core::ModelParams::default(),
        ),
    ];
    let mut session = shale_core::ArenaSession::new("Compare async runtimes", columns)
        .expect("valid arena session");
    session.columns[0].status = MessageStatus::Streaming;
    session.columns[1].status = MessageStatus::Streaming;
    session.columns[2].status = MessageStatus::Pending;
    let session_id = session.id;
    state.mode = AppMode::Arena;
    state.arena_session = Some(session);

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // While streaming, clicking remove, add, or column model selector must be no-ops.
        window.click("arena-remove-col-0", cx);
        window.click("arena-add-column", cx);
        window.click("arena-col-model-0", cx);
        window.render_frame(cx);

        assert!(window.try_find("model-picker-popover").is_none());
        let sess = view
            .read(cx)
            .state()
            .arena_session
            .as_ref()
            .expect("streaming arena session must remain active");
        assert_eq!(sess.columns.len(), 3);

        // Finish all 3 columns so streaming ends.
        view.update(cx, |v, cx| {
            for idx in 0..3 {
                v.apply_core_event(
                    CoreEvent::ArenaColumnFinished {
                        session_id,
                        column_index: idx,
                        status: MessageStatus::Complete,
                        usage: None,
                        latency: None,
                        cost_usd: None,
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);

        // Removing column 0 on a completed session resets arena_session cleanly and keeps the
        // remaining 2 slots [OpenAI, Google] ready for the next Run.
        window.click("arena-remove-col-0", cx);
        window.render_frame(cx);

        assert!(view.read(cx).state().arena_session.is_none());
        let remaining = view.read(cx).state().resolved_arena_targets();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].model_id, "gpt-4.1");
        assert_eq!(remaining[1].model_id, "gemini-2.5-pro");
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_enforces_over_budget_confirmation_for_remote_models(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    state.monthly_budget_usd = 10.0;
    state.budget_warning_pct = 80.0;
    state.confirm_over_budget_send = true;
    state.monthly_cost_summary = CostSummary {
        total_cost_usd: 12.50,
        ..CostSummary::default()
    };
    state.arena_slots = vec![
        shale_core::ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
        },
        shale_core::ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            params: ModelParams::default(),
        },
    ];

    // Both slots need a key, or Run is disabled before the budget check is reached.
    state.configured_keys = vec![ProviderKind::Anthropic, ProviderKind::OpenAi];

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let arena_input = view.read(cx).arena_composer_input().clone();
        arena_input.update(cx, |s, cx| {
            s.set_value("Compare Rust async runtimes", window, cx)
        });
        window.render_frame(cx);

        // First click must hold the send and surface the Arena over-budget banner.
        window.click("arena-run-btn", cx);
        window.render_frame(cx);

        assert!(
            view.read(cx).state().pending_arena_over_budget_confirm,
            "Arena submit over hard monthly budget must require confirmation"
        );
        assert!(
            window.try_find("arena-over-budget-banner").is_some(),
            "Arena over-budget confirmation banner must render"
        );
        assert!(
            commands.lock().unwrap().is_empty(),
            "RunArena must not be dispatched before confirmation"
        );
        assert_eq!(
            arena_input.read(cx).value().as_ref(),
            "Compare Rust async runtimes",
            "Arena prompt must remain intact while awaiting confirmation"
        );

        // Clicking 'Run anyway' confirms and dispatches RunArena.
        window.click("arena-over-budget-confirm", cx);
        window.render_frame(cx);

        assert!(
            !view.read(cx).state().pending_arena_over_budget_confirm,
            "confirming must clear pending_arena_over_budget_confirm"
        );
        let emitted: Vec<AppCommand> = commands.lock().unwrap().drain(..).collect();
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            AppCommand::RunArena { prompt, targets, .. }
                if prompt == "Compare Rust async runtimes" && targets.len() == 2
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_column_params_can_be_overridden_and_reset_from_the_header(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    state.configured_keys = vec![ProviderKind::OpenAi, ProviderKind::Anthropic];
    state.providers_loaded = true;
    state.presets_loaded = true;
    state.preferences_hydrated = true;
    let preset = state.presets[2].clone();
    state.apply_preset(&preset);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let label = |window: &mut gpui_kit::Window, idx: usize| {
            window
                .find(gpui_kit::SharedString::from(format!(
                    "arena-col-params-{idx}"
                )))
                .label()
                .expect("parameter row is labelled")
                .to_string()
        };
        assert!(label(window, 0).contains(&preset.name));

        // An invalid value keeps the editor open and blocks the run instead of being ignored.
        window.click("arena-col-params-1", cx);
        window.render_frame(cx);
        assert!(window.try_find("arena-param-editor").is_some());
        let temperature = view.read(cx).arena_param_temperature_input().clone();
        temperature.update(cx, |s, cx| s.set_value("9", window, cx));
        let composer = view.read(cx).arena_composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("Who are you?", window, cx));
        window.render_frame(cx);
        window.click("arena-run-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().arena_param_editor, Some(1));
        assert!(commands.lock().unwrap().is_empty());

        // Running with valid pending edits applies them to that column only.
        temperature.update(cx, |s, cx| s.set_value("1.25", window, cx));
        let prompt = view.read(cx).arena_param_system_prompt_input().clone();
        prompt.update(cx, |s, cx| s.set_value("Answer as a pirate.", window, cx));
        window.render_frame(cx);
        window.click("arena-run-btn", cx);
        window.render_frame(cx);
        let targets = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::RunArena { targets, .. } => Some(targets.clone()),
                _ => None,
            })
            .expect("RunArena emitted");
        assert_eq!(
            targets[0].params.system_prompt.as_deref(),
            Some(preset.system_prompt.as_str())
        );
        assert_eq!(targets[1].params.temperature, Some(1.25));
        assert_eq!(
            targets[1].params.system_prompt.as_deref(),
            Some("Answer as a pirate.")
        );
        assert!(label(window, 1).contains("Custom"));

        // Applying without edits must not turn an inheriting column into an override.
        window.click("arena-col-params-0", cx);
        window.render_frame(cx);
        window.click("arena-param-apply", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().arena_param_override(0).is_none());

        window.click("arena-col-params-1", cx);
        window.render_frame(cx);
        window.click("arena-param-reset", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().arena_param_override(1).is_none());
        assert!(label(window, 1).contains(&preset.name));
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_history_lists_reopens_and_deletes_past_runs(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    let mut session = ArenaSession::new(
        "Compare async runtimes",
        vec![
            ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default()),
            ArenaColumn::new(
                ProviderKind::Google,
                "gemini-2.5-pro",
                ModelParams::default(),
            ),
        ],
    )
    .expect("valid arena session");
    for col in &mut session.columns {
        col.status = MessageStatus::Complete;
        col.content = "Answer".into();
    }
    session.winner = Some(0);
    let session_id = session.id;
    let window_id = state.window_id;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("arena-history-toggle", cx);
        window.render_frame(cx);
        assert!(matches!(
            commands.lock().unwrap().drain(..).collect::<Vec<_>>()[..],
            [AppCommand::ListArenaSessions { limit: 100, .. }]
        ));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaSessionsListed {
                    window_id,
                    sessions: vec![shale_core::ArenaSessionSummary::new(&session, false)],
                    has_more: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let row = window
            .find("arena-history-row-0")
            .label()
            .expect("history row is labelled")
            .to_string();
        assert!(row.contains("Compare async runtimes") && row.contains("winner: "));

        window.click("arena-history-open-0", cx);
        assert!(matches!(
            commands.lock().unwrap().drain(..).collect::<Vec<_>>()[..],
            [AppCommand::OpenArenaSession { window_id: asking, session_id: id }]
                if asking == window_id && id == session_id
        ));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaSessionLoaded {
                    window_id,
                    session: Box::new(session.clone()),
                    context_message_count: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-history").is_none());
        assert!(window.try_find("arena-continue-winner").is_some());

        // Deleting needs a second, explicit click.
        window.click("arena-history-toggle", cx);
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.click("arena-history-delete-0", cx);
        window.render_frame(cx);
        assert!(commands.lock().unwrap().is_empty());
        window.click("arena-history-confirm-delete-0", cx);
        assert!(matches!(
            commands.lock().unwrap().drain(..).collect::<Vec<_>>()[..],
            [AppCommand::DeleteArenaSession { session_id: id }] if id == session_id
        ));

        // Escape closes the history and returns to the columns.
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("arena-history").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_history_stops_a_run_of_another_window(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    let session = ArenaSession::new("Costly question", vec![column.clone(), column])
        .expect("valid arena session");
    let session_id = session.id;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("arena-history-toggle", cx);
        view.update(cx, |v, cx| {
            let window_id = v.state().window_id;
            v.apply_core_event(
                CoreEvent::ArenaSessionsListed {
                    window_id,
                    sessions: Vec::new(),
                    has_more: false,
                },
                window,
                cx,
            );
            // The run starts elsewhere while the list is open here.
            v.apply_core_event(
                CoreEvent::ArenaStarted {
                    window_id: shale_core::WindowId::new(),
                    session: Box::new(session),
                },
                window,
                cx,
            );
            assert!(v.state().arena_session.is_none());
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-history-open-0").is_none());
        assert!(window.try_find("arena-history-delete-0").is_none());
        assert_eq!(
            window
                .find("arena-history-stop-0")
                .label()
                .map(|l| l.to_string()),
            Some("Stop Arena run: Costly question".to_owned())
        );

        commands.lock().unwrap().clear();
        window.click("arena-history-stop-0", cx);
        assert!(matches!(
            commands.lock().unwrap().drain(..).collect::<Vec<_>>()[..],
            [AppCommand::StopArena { session_id: id }] if id == session_id
        ));

        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::ArenaRunEnded { session_id }, window, cx);
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-history-stop-0").is_none());
        commands.lock().unwrap().clear();
        window.click("arena-history-open-0", cx);
        assert!(matches!(
            commands.lock().unwrap().drain(..).collect::<Vec<_>>()[..],
            [AppCommand::OpenArenaSession { session_id: id, .. }] if id == session_id
        ));
    })
    .unwrap();
}

#[gpui_kit::test]
fn reopening_an_arena_run_restores_its_prompt_only_in_the_window_that_asked(
    cx: &mut TestAppContext,
) {
    let past_run = |prompt: &str| {
        let mut col = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
        col.status = MessageStatus::Complete;
        col.content = "Answer".into();
        ArenaSession::new(prompt, vec![col.clone(), col]).expect("valid arena session")
    };
    let shown = past_run("Shown question");
    let first = past_run("First question\nwith a second line");
    let second = past_run("Second question");
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    state.arena_session = Some(shown.clone());
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).arena_composer_input().clone();
        let scroll = view.read(cx).arena_scroll_handle(0).unwrap().clone();
        let load = |session: &ArenaSession,
                    asked: bool,
                    window: &mut gpui_kit::Window,
                    cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                // Also when another window asks: a refused request of this window can still be
                // pending for the same run.
                v.state_mut().arena_history.pending_reopen = Some(session.id);
                let window_id = if asked {
                    v.state().window_id
                } else {
                    shale_core::WindowId::new()
                };
                let session = Box::new(session.clone());
                v.apply_core_event(
                    CoreEvent::ArenaSessionLoaded {
                        window_id,
                        session,
                        context_message_count: None,
                    },
                    window,
                    cx,
                );
            });
        };
        window.render_frame(cx);
        // Not rendered again before the checks, because layout would clamp the offset.
        let scrolled = px(-120.);
        scroll.set_offset(point(px(0.), scrolled));

        // Another window asked for this run: nothing here may move.
        load(&first, false, window, cx);
        assert_eq!(scroll.offset().y, scrolled);
        assert_eq!(composer.read(cx).value().to_string(), "");
        assert_eq!(
            view.read(cx).state().arena_session.as_ref().unwrap().id,
            shown.id
        );

        load(&first, true, window, cx);
        assert_eq!(scroll.offset().y, px(0.));
        assert_eq!(composer.read(cx).value().to_string(), first.prompt);

        // An untouched restored prompt follows the run on screen.
        load(&second, true, window, cx);
        assert_eq!(composer.read(cx).value().to_string(), second.prompt);

        // Text the user wrote stays.
        composer.update(cx, |s, cx| s.set_value("My own draft", window, cx));
        load(&first, true, window, cx);
        assert_eq!(composer.read(cx).value().to_string(), "My own draft");
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_history_stops_loading_when_the_list_fails(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("arena-history-toggle", cx);
        view.update(cx, |v, cx| {
            assert!(!v.state().arena_history.load_failed);
            v.apply_core_event(
                CoreEvent::ArenaSessionsListFailed {
                    window_id: v.state().window_id,
                },
                window,
                cx,
            );
            assert!(v.state().arena_history.load_failed);
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-history").is_some());

        // Opening the list again asks again and waits for the new answer.
        window.click("arena-history-toggle", cx);
        window.render_frame(cx);
        window.click("arena-history-toggle", cx);
        assert!(!view.read(cx).state().arena_history.load_failed);
    })
    .unwrap();
}
