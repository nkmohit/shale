//! Issue #656: thumbs up and down in chat, Arena, the palette, and Usage & Cost.

use shale_core::{ModelRatings, RatedReply, ReplyRating, Thumb};

use super::helpers::*;
use super::*;

/// A chat with two finished turns, and the targets of its two replies (rows 1 and 3).
fn chat_state() -> (shale_ui::ShaleUiState, [RatedReply; 2]) {
    let conv = Conversation::new("Ratings");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let mut parent = None;
    let replies = ["gpt-4o", "gpt-4.1"].map(|model| {
        let question = tree
            .insert_message(Message::user(conv_id, parent, "A question"))
            .unwrap();
        let message_id = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(question),
                ProviderKind::OpenAi,
                model,
                "An answer",
                MessageStatus::Complete,
            ))
            .unwrap();
        parent = Some(message_id);
        RatedReply::Message {
            conversation_id: conv_id,
            message_id,
        }
    });
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    (state, replies)
}

fn drain_ratings(commands: &Mutex<Vec<AppCommand>>) -> Vec<(RatedReply, Option<ReplyRating>)> {
    commands
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|command| match command {
            AppCommand::RateReply { reply, rating } => Some((reply, rating)),
            _ => None,
        })
        .collect()
}

/// Confirms every rating sent so far, as the engine does, and returns them.
fn confirm(
    view: &Entity<ShaleRootView>,
    commands: &Mutex<Vec<AppCommand>>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) -> Vec<(RatedReply, Option<ReplyRating>)> {
    let sent = drain_ratings(commands);
    for (reply, rating) in sent.clone() {
        view.update(cx, |v, cx| {
            v.apply_core_event(CoreEvent::ReplyRated { reply, rating }, window, cx);
        });
    }
    window.render_frame(cx);
    sent
}

#[gpui_kit::test]
fn chat_thumbs_rate_change_and_take_back_with_an_optional_note(cx: &mut TestAppContext) {
    let (state, [_, reply]) = chat_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("msg-rate-3-up").label(), Some("Good reply"));
        assert_eq!(window.find("msg-rate-3-down").label(), Some("Bad reply"));
        assert!(window.try_find("msg-rate-2-up").is_none(), "user messages");
        assert!(window.try_find("msg-rate-3-note").is_none());

        window.click("msg-rate-3-up", cx);
        let up = ReplyRating::new(Thumb::Up, None);
        assert_eq!(confirm(&view, &commands, window, cx), [(reply, Some(up))]);
        assert!(window.try_find("rating-note-input").is_none());
        assert!(window.try_find("msg-rate-3-note").is_some());

        // A thumbs down opens the note field, and Enter saves the note.
        window.click("msg-rate-3-down", cx);
        assert_eq!(
            confirm(&view, &commands, window, cx),
            [(reply, Some(ReplyRating::new(Thumb::Down, None)))]
        );
        window.input("Wrong unit", cx);
        window.press("enter", cx);
    })
    .unwrap();

    // The field reports Enter as an event, which arrives once the update above ends.
    let down = ReplyRating::new(Thumb::Down, Some("Wrong unit"));
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(
            confirm(&view, &commands, window, cx),
            [(reply, Some(down.clone()))]
        );
        assert!(window.try_find("rating-note-input").is_none());

        // Escape leaves the stored note alone.
        window.click("msg-rate-3-note", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).rating_note_input().read(cx).value().as_ref(),
            "Wrong unit"
        );
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("rating-note-input").is_none());
        assert!(drain_ratings(&commands).is_empty());
        assert_eq!(view.read(cx).state().rating(reply), Some(&down));

        // The same thumb again takes the rating back.
        window.click("msg-rate-3-down", cx);
        assert_eq!(confirm(&view, &commands, window, cx), [(reply, None)]);
        assert_eq!(view.read(cx).state().rating(reply), None);
        assert!(window.try_find("rating-note-input").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn keyboard_rates_the_last_reply_from_the_palette(cx: &mut TestAppContext) {
    let (state, [_, reply]) = chat_state();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        window.input("rate last reply: bad", cx);
        window.render_frame(cx);
        window.press("enter", cx);
        confirm(&view, &commands, window, cx);
        // The note field has the focus, so typing goes there.
        window.input("Too long", cx);
        window.press("enter", cx);
    })
    .unwrap();
    assert_eq!(
        drain_ratings(&commands),
        [(reply, Some(ReplyRating::new(Thumb::Down, Some("Too long"))))]
    );
}

#[gpui_kit::test]
fn palette_rates_nothing_while_quick_ask_covers_the_chat(cx: &mut TestAppContext) {
    let (mut state, _) = chat_state();
    state.quick_ask_open = true;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().command_palette_open);
        window.input("rate last reply: bad", cx);
        window.render_frame(cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(drain_ratings(&commands).is_empty());
        assert_eq!(view.read(cx).state().rating_note_editor, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn shortcuts_work_after_the_focused_note_field_goes_away(cx: &mut TestAppContext) {
    for taken_back_here in [true, false] {
        let (state, [_, reply]) = chat_state();
        let (handle, view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("msg-rate-3-down", cx);
            confirm(&view, &commands, window, cx);
            assert!(window.try_find("rating-note-input").is_some());

            if taken_back_here {
                window.input("Not needed", cx);
                window.click("msg-rate-3-down", cx);
                // The typed text goes with the rating and must not bring it back.
                assert_eq!(confirm(&view, &commands, window, cx), [(reply, None)]);
            } else {
                view.update(cx, |v, cx| {
                    let rating = None;
                    v.apply_core_event(CoreEvent::ReplyRated { reply, rating }, window, cx);
                });
                window.render_frame(cx);
            }
            assert!(window.try_find("rating-note-input").is_none());

            window.press(&mod_shortcut("k"), cx);
            window.render_frame(cx);
            assert!(
                view.read(cx).state().command_palette_open,
                "taken back here: {taken_back_here}"
            );
            assert!(drain_ratings(&commands).is_empty());
        })
        .unwrap();
    }
}

/// Everything that can end the writing of a note without Enter, Save or Escape.
#[derive(Debug, Clone, Copy)]
enum LeaveNote {
    MoveFocus,
    RateAnotherReply,
    OpenAnotherChat,
    CloseWindow,
    Quit,
}

#[gpui_kit::test]
fn a_note_is_saved_when_its_field_is_left(cx: &mut TestAppContext) {
    for leave in [
        LeaveNote::MoveFocus,
        LeaveNote::RateAnotherReply,
        LeaveNote::OpenAnotherChat,
        LeaveNote::CloseWindow,
        LeaveNote::Quit,
    ] {
        let (state, [other_reply, reply]) = chat_state();
        let (handle, view, commands) = mount_window(cx, state);
        // An inactive window reports no focus changes.
        cx.update_window(handle.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("msg-rate-3-down", cx);
            confirm(&view, &commands, window, cx);
            window.input("Too long", cx);
            window.render_frame(cx);
            assert!(drain_ratings(&commands).is_empty());

            match leave {
                LeaveNote::MoveFocus => window.press(&mod_shortcut("k"), cx),
                LeaveNote::RateAnotherReply => {
                    let rating = ReplyRating::new(Thumb::Up, None);
                    let reply = other_reply;
                    view.update(cx, |v, cx| {
                        let rating = Some(rating);
                        v.apply_core_event(CoreEvent::ReplyRated { reply, rating }, window, cx);
                    });
                    window.render_frame(cx);
                    window.click("msg-rate-1-note", cx);
                }
                LeaveNote::OpenAnotherChat => {
                    let (other, _) = chat_state();
                    let tree = Box::new(other.active_tree.unwrap());
                    view.update(cx, |v, cx| {
                        v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
                    });
                }
                LeaveNote::CloseWindow => window.remove_window(),
                LeaveNote::Quit => {}
            }
            if !matches!(leave, LeaveNote::CloseWindow) {
                window.render_frame(cx);
            }
        })
        .unwrap();
        if matches!(leave, LeaveNote::Quit) {
            cx.update(shale_ui::save_open_rating_notes);
        }
        assert_eq!(
            drain_ratings(&commands),
            [(reply, Some(ReplyRating::new(Thumb::Down, Some("Too long"))))],
            "{leave:?}"
        );
        if matches!(leave, LeaveNote::OpenAnotherChat) {
            cx.update_window(handle.into(), |_, window, cx| {
                assert_eq!(view.read(cx).state().rating_note_editor, None);
                window.press(&mod_shortcut("k"), cx);
                assert!(view.read(cx).state().command_palette_open);
            })
            .unwrap();
        }
    }
}

#[test]
fn a_rating_made_in_one_window_reaches_every_window_that_shows_the_reply() {
    let (mut first, [reply, _]) = chat_state();
    let mut second = shale_ui::ShaleUiState::default();
    second.active_tree = first.active_tree.clone();
    let (mut other_chat, _) = chat_state();
    second.rating_note_editor = Some(shale_ui::state::RatingNoteEditor {
        reply,
        thumb: Thumb::Down,
    });

    let rating = ReplyRating::new(Thumb::Up, Some("Clear"));
    for state in [&mut first, &mut second, &mut other_chat] {
        state.apply_core_event(CoreEvent::ReplyRated {
            reply,
            rating: Some(rating.clone()),
        });
    }
    assert_eq!(first.rating(reply), Some(&rating));
    assert_eq!(second.rating(reply), Some(&rating));
    assert_eq!(other_chat.rating(reply), None);
    // A note that is being written is saved with the newer verdict, not the old one.
    assert_eq!(second.rating_note_editor.unwrap().thumb, Thumb::Up);

    second.apply_core_event(CoreEvent::ReplyRated {
        reply,
        rating: None,
    });
    assert_eq!(second.rating(reply), None);
    assert_eq!(second.rating_note_editor, None);
}

#[gpui_kit::test]
fn arena_columns_are_rated_without_picking_a_winner(cx: &mut TestAppContext) {
    let column = |model: &str, status| {
        let mut column = ArenaColumn::new(ProviderKind::OpenAi, model, ModelParams::default());
        column.content = "An answer".into();
        column.status = status;
        column
    };
    let session = ArenaSession::new(
        "Compare",
        vec![
            column("gpt-4o", MessageStatus::Complete),
            column("gpt-4.1", MessageStatus::Streaming),
        ],
    )
    .unwrap();
    let reply = RatedReply::ArenaColumn {
        session_id: session.id,
        column_index: 0,
    };
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Arena;
    state.arena_session = Some(session);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("arena-rate-1-up").is_none(), "streaming");
        window.click("arena-rate-0-down", cx);
        confirm(&view, &commands, window, cx);
        window.input("Too long", cx);
        window.click("rating-note-save", cx);
        let rating = ReplyRating::new(Thumb::Down, Some("Too long"));
        assert_eq!(
            confirm(&view, &commands, window, cx),
            [(reply, Some(rating.clone()))]
        );
        let session = view.read(cx).state().arena_session.clone().unwrap();
        assert_eq!(session.ratings.get(&0), Some(&rating));
        assert_eq!(session.winner, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn usage_shows_approval_and_the_number_of_ratings_per_model(cx: &mut TestAppContext) {
    let row = |provider_kind, model_id: &str| ModelCostBreakdown {
        provider_kind,
        model_id: model_id.into(),
        request_count: 9,
        unpriced_requests: 0,
        usage: TokenUsage::default(),
        cost_usd: 1.0,
    };
    let ratings = |provider_kind, model_id: &str, up, down| ModelRatings {
        provider_kind,
        model_id: model_id.into(),
        up,
        down,
    };
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::UsageCost;
    let period = state.cost_period;
    state.apply_core_event(CoreEvent::CostSummaryUpdated {
        period,
        summary: CostSummary::from_breakdowns(vec![row(ProviderKind::OpenAi, "gpt-4o")]),
        monthly_summary: None,
    });
    state.apply_core_event(CoreEvent::RatingSummaryUpdated {
        period,
        by_model: vec![
            ratings(ProviderKind::OpenAi, "gpt-4o", 3, 1),
            // Same model from another provider, rated but not paid for here.
            ratings(ProviderKind::OpenRouter, "gpt-4o", 0, 2),
        ],
    });
    // Another period must not leak into the one on screen.
    state.apply_core_event(CoreEvent::RatingSummaryUpdated {
        period: CostPeriod::Last7Days,
        by_model: Vec::new(),
    });
    let (handle, _, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let label = |window: &gpui_kit::Window, id: &'static str| {
            window.find(id).label().unwrap().to_owned()
        };
        assert_eq!(
            label(window, "cost-approval-OpenAI-gpt-4o"),
            "OpenAI gpt-4o: 75% approval, 3 thumbs up of 4 rated replies"
        );
        assert!(
            label(window, "cost-approval-OpenRouter-gpt-4o")
                .contains("0% approval, 0 thumbs up of 2")
        );
        assert_eq!(
            label(window, "cost-approval-OpenAI"),
            "All OpenAI models: 75% approval, 3 thumbs up of 4 rated replies"
        );
        assert!(label(window, "cost-approval-total").contains("50% approval, 3 thumbs up of 6"));

        window.click("cost-period-7d", cx);
        window.render_frame(cx);
        assert_eq!(
            label(window, "cost-approval-total"),
            "All models: no rated replies"
        );

        // Nothing has arrived for this period, so nothing is claimed about it.
        window.click("cost-period-All", cx);
        window.render_frame(cx);
        assert_eq!(
            label(window, "cost-approval-total"),
            "All models: ratings not loaded yet"
        );
    })
    .unwrap();
}
