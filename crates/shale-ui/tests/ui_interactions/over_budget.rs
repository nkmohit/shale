//! Issue #466: every action that calls a paid model waits for the over-budget confirmation.

use super::helpers::*;
use super::*;
use gpui_kit::SharedString;
use shale_core::AutoTitleMode;
use shale_ui::state::{PaidAction, QuickAskPaidAction};

/// Chat state past a $10 budget with confirmation enabled and one stopped reply, so that
/// both Regenerate and Continue are available on row 1.
fn over_budget_state() -> (shale_ui::ShaleUiState, shale_core::ConversationId) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    state.monthly_budget_usd = 10.0;
    state.confirm_over_budget_send = true;
    state.monthly_cost_summary = CostSummary {
        total_cost_usd: 12.50,
        ..CostSummary::default()
    };
    let conv = Conversation::new("Over budget");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Explain WAL mode.");
    let reply = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "WAL appends frames",
        MessageStatus::Cancelled,
    );
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    assert!(!state.active_provider.is_local());
    assert!(state.requires_over_budget_confirm(true));
    (state, conv_id)
}

fn drain(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<AppCommand> {
    commands.lock().unwrap().drain(..).collect()
}

#[gpui_kit::test]
fn conversation_actions_hold_until_confirmed_and_then_replay(cx: &mut TestAppContext) {
    let (state, conv_id) = over_budget_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        drain(&commands);

        for action in [
            PaidAction::Regenerate,
            PaidAction::Continue,
            PaidAction::RegenerateTitle,
            PaidAction::CompactBranch,
        ] {
            match action {
                PaidAction::Regenerate => window.click(("msg-regen", 1_usize), cx),
                PaidAction::Continue => window.click("msg-continue-1", cx),
                PaidAction::CompactBranch => {
                    // The shortcut also works from Settings, where no composer is visible.
                    view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
                    window.render_frame(cx);
                    drain(&commands);
                    window.press(&mod_shortcut("shift-m"), cx);
                }
                PaidAction::RegenerateTitle => window.press(&mod_shortcut("shift-r"), cx),
            }
            window.render_frame(cx);

            let state = view.read(cx).state();
            assert_eq!(state.mode, AppMode::Chat);
            assert_eq!(
                state.active_pending_paid_command().map(|p| p.action),
                Some(action)
            );
            assert!(!state.compaction_in_progress, "nothing is running yet");
            assert!(drain(&commands).is_empty(), "{action:?} must be held");

            window.click("composer-over-budget-confirm", cx);
            window.render_frame(cx);
            assert!(view.read(cx).state().pending_paid_command.is_none());
            assert!(window.try_find("composer-over-budget-banner").is_none());

            let emitted = drain(&commands);
            assert_eq!(emitted.len(), 1, "{action:?} replays exactly once");
            let replayed_id = match (&emitted[0], action) {
                (
                    AppCommand::Regenerate {
                        conversation_id, ..
                    },
                    PaidAction::Regenerate,
                )
                | (
                    AppCommand::CompactBranch {
                        conversation_id, ..
                    },
                    PaidAction::CompactBranch,
                )
                | (
                    AppCommand::RegenerateTitle {
                        conversation_id, ..
                    },
                    PaidAction::RegenerateTitle,
                ) => *conversation_id,
                (
                    AppCommand::ContinueReply {
                        conversation_id, ..
                    },
                    PaidAction::Continue,
                ) => *conversation_id,
                (other, _) => panic!("{action:?} replayed {other:?}"),
            };
            assert_eq!(replayed_id, conv_id);
        }
        assert!(view.read(cx).state().compaction_in_progress);
    })
    .unwrap();
}

#[gpui_kit::test]
fn held_command_is_dropped_by_cancel_escape_and_conversation_change(cx: &mut TestAppContext) {
    let (state, _) = over_budget_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        drain(&commands);

        window.click(("msg-regen", 1_usize), cx);
        window.render_frame(cx);
        window.click("composer-over-budget-cancel", cx);
        assert!(view.read(cx).state().pending_paid_command.is_none());

        window.click(("msg-regen", 1_usize), cx);
        window.render_frame(cx);
        window.press("escape", cx);
        assert!(view.read(cx).state().pending_paid_command.is_none());

        // A confirmation for one conversation must not appear on top of another.
        window.click(("msg-regen", 1_usize), cx);
        view.update(cx, |v, cx| {
            v.state_mut().active_tree =
                Some(ConversationTree::new(Conversation::new("Another chat")));
            v.state_mut().rebuild_active_path_cache();
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert_dropped_with_notice(&view, cx, "Regenerate Cancelled");
        assert!(drain(&commands).is_empty());
    })
    .unwrap();
}

fn assert_dropped_with_notice(view: &Entity<ShaleRootView>, cx: &gpui_kit::App, title: &str) {
    let state = view.read(cx).state();
    assert!(state.pending_paid_command.is_none());
    assert!(
        state.notifications.iter().any(|toast| toast.title == title),
        "the user must be told that the held command was dropped"
    );
}

#[gpui_kit::test]
fn model_switch_while_held_never_bills_the_previous_model(cx: &mut TestAppContext) {
    for (provider, model) in [
        (ProviderKind::Ollama, "llama3.2"),
        (ProviderKind::Anthropic, "claude-3-5-haiku-latest"),
    ] {
        let (state, _) = over_budget_state();
        assert_ne!(state.active_model_id, model);
        let (handle, view, commands) = mount_window(cx, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            // A draft must not be sent in place of the dropped command either.
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| s.set_value("Unsent draft", window, cx));
            window.click(("msg-regen", 1_usize), cx);
            window.render_frame(cx);
            assert!(window.try_find("composer-over-budget-banner").is_some());
            drain(&commands);

            view.update(cx, |v, cx| {
                v.state_mut().select_model(provider, model);
                assert!(v.state().active_pending_paid_command().is_none());
                cx.notify();
            });
            window.render_frame(cx);
            assert!(window.try_find("composer-over-budget-banner").is_none());
            assert_dropped_with_notice(&view, cx, "Regenerate Cancelled");
            assert!(drain(&commands).is_empty());

            // Starting again uses the new model. Only a paid one asks first.
            window.click(("msg-regen", 1_usize), cx);
            if !provider.is_local() {
                assert!(drain(&commands).is_empty());
                window.render_frame(cx);
                window.click("composer-over-budget-confirm", cx);
            }
            let emitted = drain(&commands);
            assert!(
                matches!(
                    &emitted[..],
                    [AppCommand::Regenerate { provider: p, model_id, .. }]
                        if *p == provider && model_id == model
                ),
                "unexpected commands: {emitted:?}"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn branch_switch_drops_a_held_compact(cx: &mut TestAppContext) {
    let (mut state, conv_id) = over_budget_state();
    let tree = state.active_tree.as_mut().unwrap();
    let first_reply = tree.conversation().active_leaf.unwrap();
    let user_id = tree.get(first_reply).unwrap().parent_id;
    let second_reply = tree
        .insert_message(Message::assistant(
            conv_id,
            user_id,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Another answer",
            MessageStatus::Complete,
        ))
        .unwrap();
    tree.switch_to_branch(second_reply).unwrap();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("shift-m"), cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_some());
        drain(&commands);

        view.update(cx, |v, cx| {
            let tree = v.state_mut().active_tree.as_mut().unwrap();
            tree.switch_to_branch(first_reply).unwrap();
            v.state_mut().rebuild_active_path_cache();
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert_dropped_with_notice(&view, cx, "Compact Cancelled");
        assert!(!view.read(cx).state().compaction_in_progress);
        assert!(drain(&commands).is_empty());

        window.press(&mod_shortcut("shift-m"), cx);
        window.render_frame(cx);
        window.click("composer-over-budget-confirm", cx);
        let emitted = drain(&commands);
        assert!(
            matches!(
                &emitted[..],
                [AppCommand::CompactBranch { pivot_message_id: Some(pivot), .. }]
                    if *pivot == first_reply
            ),
            "unexpected commands: {emitted:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn held_command_leaves_a_streaming_quick_ask_answer_running(cx: &mut TestAppContext) {
    let (mut state, _) = over_budget_state();
    state.configured_keys.push(state.quick_ask.provider);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("What is a B-tree?", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        window.click("quick-ask-over-budget-confirm", cx);
        window.render_frame(cx);
        drain(&commands);

        let assert_still_streaming = |cx: &gpui_kit::App| {
            let state = view.read(cx).state();
            assert!(state.quick_ask_open && state.quick_ask.is_streaming);
        };

        // Cancel and Escape drop only the question. The card and its answer stay.
        for cancel_with_escape in [false, true] {
            window.press(&mod_shortcut("shift-m"), cx);
            window.render_frame(cx);
            assert_still_streaming(cx);
            assert!(
                window
                    .try_find("quick-ask-command-over-budget-banner")
                    .is_some()
            );
            if cancel_with_escape {
                window.press("escape", cx);
            } else {
                window.click("quick-ask-command-over-budget-cancel", cx);
            }
            window.render_frame(cx);
            assert!(view.read(cx).state().pending_paid_command.is_none());
            assert_still_streaming(cx);
        }
        assert!(drain(&commands).is_empty());

        window.press(&mod_shortcut("shift-m"), cx);
        window.render_frame(cx);
        window.click("quick-ask-command-over-budget-confirm", cx);
        assert_still_streaming(cx);
        let emitted = drain(&commands);
        assert!(
            matches!(&emitted[..], [AppCommand::CompactBranch { .. }]),
            "unexpected commands: {emitted:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn local_provider_and_disabled_confirmation_are_never_held(cx: &mut TestAppContext) {
    let (state, _) = over_budget_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        drain(&commands);

        view.update(cx, |v, _| {
            v.state_mut().confirm_over_budget_send = false;
        });
        window.click(("msg-regen", 1_usize), cx);
        assert_eq!(drain(&commands).len(), 1);

        view.update(cx, |v, _| {
            v.state_mut().confirm_over_budget_send = true;
            v.state_mut().active_provider = ProviderKind::Ollama;
            // A model name that only a hosted service offers would have an unknown price.
            v.state_mut().active_model_id = "llama3.2".into();
        });
        window.click(("msg-regen", 1_usize), cx);
        assert_eq!(drain(&commands).len(), 1);
        // A reply is continued with its own model, which is not the local one.
        window.click("msg-continue-1", cx);
        assert!(drain(&commands).is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn quick_ask_holds_ask_and_open_in_chat_until_confirmed(cx: &mut TestAppContext) {
    let (mut state, _) = over_budget_state();
    // With a key configured, only the budget can stop the request.
    state.configured_keys.push(state.quick_ask.provider);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-quick-ask", cx);
        let input = view.read(cx).quick_ask_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("What is a B-tree?", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        drain(&commands);

        // Pressing Enter twice must not count as a confirmation.
        window.press("enter", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        let quick_ask = &view.read(cx).state().quick_ask;
        assert_eq!(quick_ask.error, None);
        assert_eq!(
            quick_ask.pending_over_budget_confirm,
            Some(QuickAskPaidAction::Ask)
        );
        assert!(!quick_ask.is_streaming);
        assert!(drain(&commands).is_empty());

        // Escape cancels the confirmation first and keeps the card open.
        window.press("escape", cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert_eq!(
            view.read(cx).state().quick_ask.pending_over_budget_confirm,
            None
        );

        window.press("enter", cx);
        window.render_frame(cx);
        window.click("quick-ask-over-budget-confirm", cx);
        let emitted = drain(&commands);
        assert!(
            matches!(&emitted[..], [AppCommand::RunQuickAsk { prompt, .. }] if prompt == "What is a B-tree?"),
            "unexpected commands: {emitted:?}"
        );
        assert!(view.read(cx).state().quick_ask.is_streaming);

        // Opening in chat before the answer completes streams a new reply, so it is held too,
        // and the running answer is left alone until the user confirms.
        window.render_frame(cx);
        window.click("quick-ask-promote", cx);
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert_eq!(
            state.quick_ask.pending_over_budget_confirm,
            Some(QuickAskPaidAction::OpenInChat)
        );
        assert!(state.quick_ask.is_streaming && state.pending_sends.is_empty());
        assert!(drain(&commands).is_empty());

        window.click("quick-ask-over-budget-confirm", cx);
        let emitted = drain(&commands);
        assert!(
            emitted
                .iter()
                .any(|c| matches!(c, AppCommand::StartConversation { .. })),
            "unexpected commands: {emitted:?}"
        );
        assert!(!view.read(cx).state().pending_sends.is_empty());
        assert!(!view.read(cx).state().quick_ask_open);
    })
    .unwrap();
}

fn assert_question(window: &gpui_kit::Window, surface: &str, expected_end: &str) {
    let id = SharedString::from(format!("{surface}-over-budget-question"));
    assert_eq!(
        window.find(id).label(),
        Some(format!("Monthly spend ($12.50) reached your $10.00 budget. {expected_end}").as_str())
    );
}

#[gpui_kit::test]
fn question_names_the_model_that_is_billed_for_each_action(cx: &mut TestAppContext) {
    const ACTIVE: &str = "claude-sonnet-4-20250514";
    const FAST: &str = shale_core::DEFAULT_ANTHROPIC_FAST_MODEL_ID;
    let (state, _) = over_budget_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, _| {
            v.state_mut().select_model(ProviderKind::Anthropic, ACTIVE);
        });
        window.render_frame(cx);
        drain(&commands);

        // Only a title request can be billed to a model other than the active one.
        for (mode, title_model) in [
            (AutoTitleMode::Off, ACTIVE),
            (AutoTitleMode::ActiveModel, ACTIVE),
            (AutoTitleMode::FastModel, FAST),
        ] {
            view.update(cx, |v, _| v.state_mut().auto_title_mode = mode);
            for (verb, model) in [
                ("Regenerate", ACTIVE),
                ("Continue", ACTIVE),
                ("Compact", ACTIVE),
                ("Retitle", title_model),
            ] {
                match verb {
                    "Regenerate" => window.click(("msg-regen", 1_usize), cx),
                    "Continue" => window.click("msg-continue-1", cx),
                    "Compact" => window.press(&mod_shortcut("shift-m"), cx),
                    _ => window.press(&mod_shortcut("shift-r"), cx),
                }
                window.render_frame(cx);
                assert_question(window, "composer", &format!("{verb} anyway with {model}?"));
                window.click("composer-over-budget-cancel", cx);
                window.render_frame(cx);
            }
        }

        // Changing the title setting changes the billed model, so the question is dropped.
        window.press(&mod_shortcut("shift-r"), cx);
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.state_mut().auto_title_mode = AutoTitleMode::ActiveModel;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert_dropped_with_notice(&view, cx, "Retitle Cancelled");

        // A draft is sent with the model shown next to the input, so no model is named.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("Draft", window, cx));
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_question(window, "composer", "Send anyway?");

        for (action, question) in [
            (QuickAskPaidAction::Ask, "Ask anyway?"),
            (QuickAskPaidAction::OpenInChat, "Open in chat anyway?"),
        ] {
            view.update(cx, |v, cx| {
                v.state_mut().quick_ask_open = true;
                v.state_mut().quick_ask.pending_over_budget_confirm = Some(action);
                cx.notify();
            });
            window.render_frame(cx);
            assert_question(window, "quick-ask", question);
        }

        view.update(cx, |v, cx| {
            v.state_mut().quick_ask_open = false;
            v.state_mut().mode = AppMode::Arena;
            v.state_mut().pending_arena_over_budget_confirm = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert_question(window, "arena", "Run anyway?");
        assert!(drain(&commands).is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_question_wraps_inside_the_quick_ask_card(cx: &mut TestAppContext) {
    const LONG_MODEL: &str = "meta-llama/llama-4-maverick-17b-128e-instruct-fp8-preview-20250401-\
                              with-a-long-deployment-suffix";
    let (state, _) = over_budget_state();
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let mut heights = Vec::new();
        for model in ["o3", LONG_MODEL] {
            view.update(cx, |v, cx| {
                v.state_mut().select_model(ProviderKind::OpenRouter, model);
                v.state_mut().quick_ask_open = true;
                cx.notify();
            });
            window.render_frame(cx);
            window.press(&mod_shortcut("shift-r"), cx);
            window.render_frame(cx);
            let surface = "quick-ask-command";
            assert_question(window, surface, &format!("Retitle anyway with {model}?"));
            let question = window
                .find("quick-ask-command-over-budget-question")
                .bounds();
            let confirm = window
                .find("quick-ask-command-over-budget-confirm")
                .bounds();
            assert!(
                question.right() <= confirm.left(),
                "text must not run under the button"
            );
            heights.push(question.size.height);
        }
        assert!(
            heights[1] > heights[0],
            "the long name must move to another line, not be cut off: {heights:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn raising_the_budget_removes_every_open_question(cx: &mut TestAppContext) {
    let (state, _) = over_budget_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(("msg-regen", 1_usize), cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_some());
        drain(&commands);

        view.update(cx, |v, cx| {
            let state = v.state_mut();
            state.pending_over_budget_confirm = true;
            state.pending_arena_over_budget_confirm = true;
            state.quick_ask.pending_over_budget_confirm = Some(QuickAskPaidAction::Ask);
            state.monthly_budget_usd = 50.0;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("composer-over-budget-banner").is_none());
        assert_dropped_with_notice(&view, cx, "Regenerate Cancelled");
        let state = view.read(cx).state();
        assert!(!state.pending_over_budget_confirm);
        assert!(!state.pending_arena_over_budget_confirm);
        assert_eq!(state.quick_ask.pending_over_budget_confirm, None);
        assert!(drain(&commands).is_empty(), "nothing is sent on its own");

        // Within the new budget the action runs without a question.
        window.click(("msg-regen", 1_usize), cx);
        assert!(matches!(
            &drain(&commands)[..],
            [AppCommand::Regenerate { .. }]
        ));
    })
    .unwrap();
}
