//! "Arena from here" (#544) and the per-column Stop and Retry buttons (#545).

use super::helpers::*;
use super::*;

fn take_commands(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<AppCommand> {
    commands.lock().unwrap().drain(..).collect()
}

fn arena_target(kind: ProviderKind, model_id: &str) -> shale_core::ArenaTarget {
    shale_core::ArenaTarget::new(kind, model_id, ModelParams::default())
}

/// A chat with one finished exchange, two Arena slots, and a chat system prompt.
fn chat_state() -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Queue design");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = tree
        .insert_message(Message::user(conv_id, None, "Which queue?"))
        .unwrap();
    tree.insert_message(Message::assistant(
        conv_id,
        Some(user),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "A bounded one.",
        MessageStatus::Complete,
    ))
    .unwrap();
    state.active_tree = Some(tree);
    state.model_params.system_prompt = Some("Be brief.".into());
    state.arena_slots = vec![
        arena_target(ProviderKind::Anthropic, "claude-sonnet-4-20250514"),
        arena_target(ProviderKind::OpenAi, "gpt-4o"),
    ];
    state.arena_slots_customized = true;
    // Both slots need a key, or Run is disabled.
    state.configured_keys = vec![ProviderKind::Anthropic, ProviderKind::OpenAi];
    state
}

/// The branch point stays when another chat is opened. The columns still answer like its chat.
#[gpui_kit::test]
fn arena_columns_never_get_the_prompt_of_another_open_chat(cx: &mut TestAppContext) {
    let mut state = chat_state();
    let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
    let leaf = state
        .active_tree
        .as_ref()
        .and_then(|tree| tree.conversation().active_leaf)
        .unwrap();
    assert!(state.set_arena_branch_point(leaf));
    let mut other = Conversation::new("Other chat");
    other.model_params = Some(ModelParams {
        system_prompt: Some("Secret of the other chat.".into()),
        ..ModelParams::default()
    });
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            let tree = Box::new(ConversationTree::new(other));
            v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
            v.set_mode(AppMode::Arena, window, cx);
        });
        assert_eq!(
            view.read(cx).state().model_params.system_prompt.as_deref(),
            Some("Secret of the other chat.")
        );
        window.render_frame(cx);
        let input = view.read(cx).arena_composer_input().clone();
        input.update(cx, |s, cx| s.set_value("How large?", window, cx));
        window.render_frame(cx);
        take_commands(&commands);
        window.click("arena-run-btn", cx);
        let sent = take_commands(&commands);
        let [
            AppCommand::RunArenaFromConversation {
                conversation_id: sent_to,
                targets,
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("expected one contextual run, got {sent:?}");
        };
        assert_eq!(*sent_to, conversation_id);
        assert!(
            targets
                .iter()
                .all(|t| t.params.system_prompt.as_deref() == Some("Be brief.")),
            "{targets:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_from_here_runs_on_the_branch_and_continue_returns_to_it(cx: &mut TestAppContext) {
    let state = chat_state();
    let (conversation_id, leaf) = {
        let conv = state.active_tree.as_ref().unwrap().conversation();
        (conv.id, conv.active_leaf.unwrap())
    };
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(("msg-arena", 1usize), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
        assert_eq!(
            window.find("arena-context-bar").label(),
            Some("Continuing Queue design with 2 messages of context")
        );

        let input = view.read(cx).arena_composer_input().clone();
        input.update(cx, |s, cx| s.set_value("How large?", window, cx));
        window.render_frame(cx);
        take_commands(&commands);
        window.click("arena-run-btn", cx);
        let sent = take_commands(&commands);
        let [
            AppCommand::RunArenaFromConversation {
                conversation_id: sent_conversation,
                leaf_id,
                prompt,
                targets,
                use_knowledge: false,
                ..
            },
        ] = sent.as_slice()
        else {
            panic!("expected one contextual run, got {sent:?}");
        };
        assert_eq!((*sent_conversation, *leaf_id), (conversation_id, leaf));
        assert_eq!(prompt, "How large?");
        assert!(
            targets
                .iter()
                .all(|t| t.params.system_prompt.as_deref() == Some("Be brief.")),
            "columns must answer with the chat's parameters"
        );

        // The engine reports the run, one column completes, and the user continues with it.
        let columns = targets
            .iter()
            .map(|t| {
                shale_core::ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone())
            })
            .collect();
        let context = shale_core::ArenaContext {
            conversation_id,
            leaf_id: leaf,
            user_message_id: shale_core::MessageId::new(),
            use_knowledge: false,
        };
        let mut session = shale_core::ArenaSession::new("How large?", columns)
            .unwrap()
            .with_context(context);
        session.columns[1].content = "1024 slots.".into();
        session.columns[1].status = MessageStatus::Complete;
        session.columns[0].status = MessageStatus::Cancelled;
        let session_id = session.id;
        let branches = session.branch_messages(chrono::Utc::now(), |_| false);
        let winner_id = branches[1].id;
        view.update(cx, |v, cx| {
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
        window.click("arena-continue-chat-1", cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(
                sent.as_slice(),
                [AppCommand::PickArenaWinner { session_id: picked, column_index: 1, blind: false }]
                    if *picked == session_id
            ),
            "continuing must not create a new conversation: {sent:?}"
        );
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::BranchesAdded {
                    conversation_id,
                    messages: branches,
                    active_leaf: Some(winner_id),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert_eq!(state.active_message_count(), 4);
        assert_eq!(state.active_row_index(winner_id), Some(3));

        // Without the context bar, a run is standalone again. It still uses the chat's parameters.
        window.click("mode-arena", cx);
        window.render_frame(cx);
        window.click("arena-context-clear", cx);
        input.update(cx, |s, cx| s.set_value("Standalone", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("arena-context-bar").is_none());
        take_commands(&commands);
        window.click("arena-run-btn", cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(
                sent.as_slice(),
                [AppCommand::RunArena { targets, .. }]
                    if targets
                        .iter()
                        .all(|t| t.params.system_prompt.as_deref() == Some("Be brief."))
            ),
            "{sent:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn column_stop_and_retry_buttons_act_on_one_column(cx: &mut TestAppContext) {
    let mut state = chat_state();
    let columns = state
        .arena_slots
        .iter()
        .map(|t| {
            shale_core::ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone())
        })
        .collect();
    let mut session = shale_core::ArenaSession::new("Compare", columns).unwrap();
    session.columns[0].status = MessageStatus::Streaming;
    session.columns[1].status = MessageStatus::Error("429".into());
    let session_id = session.id;
    state.arena_session = Some(session);
    state.mode = AppMode::Arena;
    state.confirm_over_budget_send = true;
    state.monthly_budget_usd = 10.0;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-retry-col-0").is_none());
        assert!(window.try_find("arena-stop-col-1").is_none());
        take_commands(&commands);

        window.click("arena-stop-col-0", cx);
        window.click("arena-retry-col-1", cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(
                sent.as_slice(),
                [
                    AppCommand::StopArenaColumn { session_id: stopped, column_index: 0 },
                    AppCommand::RetryArenaColumn { session_id: retried, column_index: 1, target, .. },
                ] if *stopped == session_id && *retried == session_id && target.model_id == "gpt-4o"
            ),
            "{sent:?}"
        );

        let restarted =
            shale_core::ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ArenaColumnRestarted {
                    session_id,
                    column_index: 1,
                    column: Box::new(restarted),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("arena-col-error-1").is_none());
        assert!(window.try_find("arena-stop-col-1").is_some());

        // Over budget, a retry asks first and then sends only that column.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::CostSummaryUpdated {
                    period: shale_core::CostPeriod::Last30Days,
                    summary: CostSummary::default(),
                    monthly_summary: Some(CostSummary {
                        total_cost_usd: 12.5,
                        ..CostSummary::default()
                    }),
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
        take_commands(&commands);
        window.click("arena-retry-col-1", cx);
        window.render_frame(cx);
        assert!(take_commands(&commands).is_empty());
        window.click("arena-over-budget-confirm", cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(
                sent.as_slice(),
                [AppCommand::RetryArenaColumn {
                    column_index: 1,
                    ..
                }]
            ),
            "{sent:?}"
        );
    })
    .unwrap();
}

/// The engine holds back a chat that ran locally. The window names the hosted columns, and one
/// button sends exactly the request that was held.
#[gpui_kit::test]
fn arena_question_names_the_hosted_columns_and_sends_only_what_it_asked(cx: &mut TestAppContext) {
    let mut state = chat_state();
    let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
    let leaf = state
        .active_tree
        .as_ref()
        .and_then(|tree| tree.conversation().active_leaf)
        .unwrap();
    assert!(state.set_arena_branch_point(leaf));
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        window.render_frame(cx);
        let input = view.read(cx).arena_composer_input().clone();
        let own_id = view.read(cx).state().window_id;
        let hold = |window_id, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| {
                for event in [
                    CoreEvent::ArenaPromptReturned {
                        window_id,
                        prompt: "How large?".into(),
                    },
                    CoreEvent::ArenaLeavesDevice {
                        window_id,
                        request: shale_core::ArenaRequest::Run {
                            conversation_id,
                            prompt: "How large?".into(),
                        },
                        columns: vec![1],
                    },
                ] {
                    v.apply_core_event(event, window, cx);
                }
            });
            window.render_frame(cx);
        };
        // The request of another window is not this one's to confirm.
        hold(shale_core::WindowId::new(), window, cx);
        assert!(window.try_find("arena-leaves-device-banner").is_none());
        assert_eq!(input.read(cx).value().as_ref(), "");

        input.update(cx, |s, cx| s.set_value("How large?", window, cx));
        window.render_frame(cx);
        window.click("arena-run-btn", cx);
        let first = take_commands(&commands);
        assert!(matches!(first.last(),
            Some(AppCommand::RunArenaFromConversation { may_leave_device, .. })
                if may_leave_device.is_empty()
        ));
        hold(own_id, window, cx);
        assert_eq!(input.read(cx).value().as_ref(), "How large?");
        let question = window.find("arena-leaves-device-question");
        let label = question.label().expect("label");
        assert!(label.contains("nothing was sent"), "{label}");
        assert!(label.contains("column 2 (gpt-4o, OpenAI)"), "{label}");
        assert!(!label.contains("column 1"), "{label}");

        // A changed prompt is another request.
        input.update(cx, |s, cx| s.set_value("How small?", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("arena-leaves-device-banner").is_none());
        input.update(cx, |s, cx| s.set_value("How large?", window, cx));
        window.render_frame(cx);
        assert!(take_commands(&commands).is_empty());

        window.click("arena-leaves-device-confirm", cx);
        window.render_frame(cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(sent.as_slice(),
                [AppCommand::RunArenaFromConversation { prompt, may_leave_device, .. }]
                    if prompt == "How large?" && *may_leave_device == [1]
            ),
            "{sent:?}"
        );
        assert_eq!(input.read(cx).value().as_ref(), "");
        assert!(window.try_find("arena-leaves-device-banner").is_none());

        // Cancel leaves the prompt and sends nothing.
        hold(own_id, window, cx);
        window.click("arena-leaves-device-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("arena-leaves-device-banner").is_none());
        assert_eq!(input.read(cx).value().as_ref(), "How large?");
        assert!(take_commands(&commands).is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn arena_question_for_a_retry_sends_that_column(cx: &mut TestAppContext) {
    let mut state = chat_state();
    let columns = state
        .arena_slots
        .iter()
        .map(|t| {
            shale_core::ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone())
        })
        .collect();
    let mut session = shale_core::ArenaSession::new("How large?", columns).unwrap();
    for column in &mut session.columns {
        column.status = MessageStatus::Cancelled;
    }
    let session_id = session.id;
    state.mode = AppMode::Arena;
    state.arena_session = Some(session);
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        take_commands(&commands);
        window.click("arena-retry-col-1", cx);
        assert!(matches!(
            take_commands(&commands).as_slice(),
            [AppCommand::RetryArenaColumn {
                may_leave_device: false,
                ..
            }]
        ));
        view.update(cx, |v, cx| {
            let event = CoreEvent::ArenaLeavesDevice {
                window_id: v.state().window_id,
                request: shale_core::ArenaRequest::Retry { session_id },
                columns: vec![1],
            };
            v.apply_core_event(event, window, cx);
        });
        window.render_frame(cx);
        window.click("arena-leaves-device-confirm", cx);
        let sent = take_commands(&commands);
        assert!(
            matches!(
                sent.as_slice(),
                [AppCommand::RetryArenaColumn {
                    column_index: 1,
                    may_leave_device: true,
                    ..
                }]
            ),
            "{sent:?}"
        );
    })
    .unwrap();
}
