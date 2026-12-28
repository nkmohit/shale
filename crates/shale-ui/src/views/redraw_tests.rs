//! Counts how often the root view is drawn and how often text is worked through, so that
//! repeated frames of an unchanged window stay free of repeated work.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, AppContext as _, Context, Entity, Focusable as _,
    IntoElement, ParentElement as _, Render, Styled as _, TestAppContext, VisualTestContext,
    Window, WindowHandle, div, hsla, px, size,
};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, ConversationTree,
    CoreEvent, Message, MessageId, MessageStatus, ProviderKind,
};

use super::{FRAME_SAMPLER_SETTLE_FRAMES, ShaleRootView};
use crate::motion::{STREAM_CARET_BLINK_MS, render_streaming_caret};
use crate::state::ShaleUiState;

/// Frame interval of the simulated 125 Hz display. Two blink cycles of the streaming caret are a
/// whole number of these frames.
const FRAME: Duration = Duration::from_millis(8);
const FRAMES_PER_SECOND: usize = 125;

fn mount(
    cx: &mut TestAppContext,
    state: ShaleUiState,
) -> (WindowHandle<Root>, Entity<ShaleRootView>) {
    cx.update(gpui_kit::init);
    let mut root = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        root = Some(view.clone());
        Root::new(view, window, cx)
    });
    (handle, root.expect("root view mounted"))
}

/// Lets `frames` frames pass on a simulated display. A test window draws whenever a view in it
/// was notified, as a real window does on its next frame.
fn pass_frames<V: 'static>(cx: &mut TestAppContext, handle: WindowHandle<V>, frames: usize) {
    for _frame in 0..frames {
        cx.executor().advance_clock(FRAME);
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx);
        })
        .unwrap();
    }
}

fn reply_tree(
    content: &str,
    reasoning: Option<&str>,
    status: MessageStatus,
) -> (ConversationTree, ConversationId, MessageId) {
    let conversation = Conversation::new("Redraws");
    let conversation_id = conversation.id;
    let prompt = Message::user(conversation_id, None, "Write some code.");
    let mut reply = Message::assistant(
        conversation_id,
        Some(prompt.id),
        ProviderKind::OpenAiCompatible,
        "local-model",
        content,
        status,
    );
    reply.reasoning = reasoning.map(str::to_owned);
    let reply_id = reply.id;
    let tree = ConversationTree::from_messages(conversation, vec![prompt, reply]).expect("tree");
    (tree, conversation_id, reply_id)
}

/// Counts its own renders, standing in for the root view around one or more elements.
struct CountingView {
    renders: usize,
    children: usize,
    child: fn(usize) -> AnyElement,
}

impl Render for CountingView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        div()
            .size_full()
            .children((0..self.children).map(self.child))
    }
}

/// Mounts `children` elements 15 frames apart, then counts the renders during `frames` frames.
fn count_renders(
    cx: &mut TestAppContext,
    children: usize,
    frames: usize,
    child: fn(usize) -> AnyElement,
) -> usize {
    let handle = cx.open_window(size(px(200.), px(100.)), |_, _| CountingView {
        renders: 0,
        children: 0,
        child,
    });
    for mounted in 1..=children {
        handle
            .update(cx, |view, _, cx| {
                view.children = mounted;
                cx.notify();
            })
            .unwrap();
        pass_frames(cx, handle, 15);
    }
    let before = handle.update(cx, |view, _, _| view.renders).unwrap();
    pass_frames(cx, handle, frames);
    handle.update(cx, |view, _, _| view.renders).unwrap() - before
}

#[gpui_kit::test]
fn streaming_carets_redraw_the_view_around_them_twice_per_cycle(cx: &mut TestAppContext) {
    fn caret(ix: usize, reduced_motion: bool) -> AnyElement {
        render_streaming_caret(format!("caret-{ix}"), hsla(0., 1., 0.5, 1.), reduced_motion)
    }
    let cycle = Duration::from_millis(2 * STREAM_CARET_BLINK_MS);
    let two_cycles = (2 * cycle.as_millis() / FRAME.as_millis()) as usize;
    assert_eq!(FRAME * two_cycles as u32, 2 * cycle);

    // Shows that the simulated display does drive animations that redraw on every frame.
    let smooth = count_renders(cx, 1, two_cycles, |_| {
        div()
            .with_animation(
                "pulse",
                Animation::new(Duration::from_secs(1)).repeat(),
                |el, delta| el.opacity(delta),
            )
            .into_any_element()
    });
    assert!(smooth >= two_cycles - 1, "{smooth} renders");

    // Four carets, as in an Arena, start at different times but blink together.
    for carets in [1, 4] {
        let blinking = count_renders(cx, carets, two_cycles, |ix| caret(ix, false));
        assert_eq!(blinking, 4, "{carets} blinking carets");
        let steady = count_renders(cx, carets, two_cycles, |ix| caret(ix, true));
        assert_eq!(steady, 0, "{carets} steady carets");
    }
}

#[gpui_kit::test]
fn waiting_for_the_first_token_hardly_redraws_the_root_view(cx: &mut TestAppContext) {
    let (tree, conversation_id, reply_id) = reply_tree("", None, MessageStatus::Pending);
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view) = mount(cx, state);
    // Entrance transitions end within the first second.
    pass_frames(cx, handle, FRAMES_PER_SECOND);

    let caret_is_shown = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, _| {
            let caret = format!("stream-caret-msg-{}", reply_id.as_uuid());
            window.try_find(caret).is_some()
        })
        .unwrap()
    };
    let renders_in_one_second = |cx: &mut TestAppContext| {
        let before = cx.read_entity(&view, |view, _| view.render_count);
        pass_frames(cx, handle, FRAMES_PER_SECOND);
        cx.read_entity(&view, |view, _| view.render_count) - before
    };
    assert!(caret_is_shown(cx), "caret must be on screen");
    let renders = renders_in_one_second(cx);
    assert!(
        (1..=2).contains(&renders),
        "{renders} root renders in one second"
    );

    // Once the reply has ended, nothing is drawn any more.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            let finished = CoreEvent::StreamFinished {
                conversation_id,
                message_id: reply_id,
                usage: None,
                latency: None,
                pricing: None,
                status: MessageStatus::Complete,
            };
            view.apply_core_event(finished, window, cx);
        });
    })
    .unwrap();
    pass_frames(cx, handle, FRAMES_PER_SECOND);
    assert!(!caret_is_shown(cx), "caret must be gone");
    assert_eq!(renders_in_one_second(cx), 0);
}

#[gpui_kit::test]
fn repeated_frames_do_not_recount_the_draft_or_its_attachments(cx: &mut TestAppContext) {
    let text = "2026-01-01 a log line of ordinary length\n".repeat(12_000);
    let mut state = ShaleUiState::default();
    state.inspector_collapsed = false;
    state.composer_attachments = vec![Attachment {
        id: AttachmentId::new(),
        name: "large.log".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: text.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(text.as_bytes())),
        blob_sha256: None,
    }];
    let (handle, view) = mount(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input.clone();
        composer.update(cx, |input, cx| {
            input.set_value("Explain this log", window, cx);
        });
        window.render_frame(cx);
        assert!(
            window.try_find("inspector-context-budget").is_some(),
            "the Inspector must show the budget too"
        );
        let scans = view.read(cx).composer_turn.draft_scans();
        let renders = view.read(cx).render_count;
        let computations = view.read(cx).state.next_turn_computations();
        for _frame in 0..20 {
            view.update(cx, |_, cx| cx.notify());
            window.render_frame(cx);
        }
        let renders = view.read(cx).render_count - renders;
        assert!(renders >= 20);
        // The composer and the Inspector share one estimate, which only a change replaces.
        assert_eq!(view.read(cx).state.next_turn_computations(), computations);
        assert_eq!(view.read(cx).composer_turn.draft_scans(), scans);

        // An edit of the same length is seen, and does not touch the attachment.
        composer.update(cx, |input, cx| {
            input.set_value("E,p,a,n,t,i, log", window, cx);
        });
        window.render_frame(cx);
        let root = view.read(cx);
        assert_eq!(root.composer_turn.draft_scans(), scans + 1);
        assert_eq!(root.state.next_turn_computations(), computations + 1);
        assert_eq!(
            root.composer_turn.estimate.budget,
            root.state.next_turn_context_budget("E,p,a,n,t,i, log")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn repeated_frames_do_not_rescan_visible_replies(cx: &mut TestAppContext) {
    let code = |name: &str| {
        let body = format!("    let {name} = 1;\n").repeat(12);
        format!("Here it is:\n\n```rust\nfn main() {{\n{body}}}\n```\n")
    };
    let (tree, conversation_id, reply_id) =
        reply_tree(&code("aaa"), Some("Thinking"), MessageStatus::Streaming);
    let mut replaced = tree.clone();
    replaced.get_mut(reply_id).expect("reply").content = code("bbb");
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    state.expanded_reasoning.insert(reply_id);
    let (handle, view) = mount(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let work_after_frames = |window: &mut Window, cx: &mut gpui_kit::App| {
            for _frame in 0..10 {
                view.update(cx, |_, cx| cx.notify());
                window.render_frame(cx);
            }
            view.read(cx).state.message_text_work()
        };
        let artifact_text = |cx: &gpui_kit::App| {
            let state = &view.read(cx).state;
            let reply = state.active_tree.as_ref().and_then(|t| t.get(reply_id));
            let artifacts = state.message_artifacts_shared(reply.expect("reply"));
            artifacts.first().expect("one artifact").content.clone()
        };

        let [bodies, counts, artifacts, reasonings] = work_after_frames(window, cx);
        assert_eq!([counts, artifacts, reasonings], [1, 1, 1]);
        assert!(artifact_text(cx).contains("aaa"));

        // New answer text is scanned once, and the reasoning is left alone.
        let delta = |text: &str, reasoning: Option<&str>| CoreEvent::StreamDelta {
            conversation_id,
            message_id: reply_id,
            text_delta: text.into(),
            reasoning_delta: reasoning.map(str::to_owned),
        };
        view.update(cx, |view, cx| {
            view.apply_core_event(delta("More text.", None), window, cx);
        });
        let expected = [bodies + 1, 2, 2, 1];
        assert_eq!(work_after_frames(window, cx), expected);

        // New reasoning is copied once, and the answer is left alone.
        view.update(cx, |view, cx| {
            view.apply_core_event(delta("", Some(" harder")), window, cx);
        });
        let expected = [bodies + 1, 2, 2, 2];
        assert_eq!(work_after_frames(window, cx), expected);

        // The same message with other text of the original length must not show old artifacts.
        view.update(cx, |view, cx| {
            let tree = Box::new(replaced);
            view.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
        });
        work_after_frames(window, cx);
        let shown = artifact_text(cx);
        assert!(shown.contains("bbb") && !shown.contains("aaa"), "{shown}");
    })
    .unwrap();
}

#[gpui_kit::test]
fn perf_chip_lets_an_idle_window_sleep(cx: &mut TestAppContext) {
    let mut state = ShaleUiState::default();
    state.show_perf_chip = true;
    let (handle, view) = mount(cx, state);
    cx.update_window(handle.into(), |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    // Twice the settle window leaves room for a frame that something else asked for.
    let frame_limit = 2 * FRAME_SAMPLER_SETTLE_FRAMES;
    let frames_until_idle = |cx: &mut TestAppContext| {
        (0..=frame_limit)
            .find(|_| {
                // The sampler publishes on its first samples, so let its own redraw happen too.
                cx.run_until_parked();
                cx.update_window(handle.into(), |_, window, cx| {
                    window.simulate_next_frame(cx)
                })
                .unwrap()
                    == 0
            })
            .expect("the window must run out of requested frames")
    };
    // The caret of the focused composer stops blinking first.
    pass_frames(cx, handle, 6 * FRAMES_PER_SECOND);
    assert_eq!(
        frames_until_idle(cx),
        0,
        "idle window still asks for frames"
    );

    // A redraw resumes sampling, which then settles again.
    view.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(frames_until_idle(cx) >= FRAME_SAMPLER_SETTLE_FRAMES);
    assert_eq!(frames_until_idle(cx), 0);

    // A redraw that only updates the chip does not.
    view.update(cx, |view, cx| {
        view.frame_timing.reset();
        let start = std::time::Instant::now();
        view.record_frame_timestamp(start, cx);
        view.record_frame_timestamp(start + Duration::from_millis(20), cx);
        assert!(view.frame_sampler_redraw, "the chip must have been updated");
    });
    cx.run_until_parked();
    assert_eq!(frames_until_idle(cx), 0);
}

#[gpui_kit::test]
fn the_caret_does_not_redraw_an_idle_or_inactive_window(cx: &mut TestAppContext) {
    let (handle, view) = mount(cx, ShaleUiState::default());
    let renders_in_seconds = |cx: &mut TestAppContext, seconds: usize| {
        let before = cx.read_entity(&view, |view, _| view.render_count);
        pass_frames(cx, handle, seconds * FRAMES_PER_SECOND);
        cx.read_entity(&view, |view, _| view.render_count) - before
    };
    let composer_is_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            let input = view.read(cx).composer_input().read(cx);
            input.focus_handle(cx).is_focused(window)
        })
        .unwrap()
    };

    // Opened in the background. Entrance transitions end within the first second.
    VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    pass_frames(cx, handle, FRAMES_PER_SECOND);
    assert!(composer_is_focused(cx));
    assert_eq!(renders_in_seconds(cx, 3), 0, "opened in the background");

    // Active: the caret blinks, and rests when nobody types.
    cx.update_window(handle.into(), |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    let blinks = renders_in_seconds(cx, 3);
    assert!((4..=8).contains(&blinks), "{blinks} renders while blinking");
    pass_frames(cx, handle, 3 * FRAMES_PER_SECOND);
    assert_eq!(renders_in_seconds(cx, 3), 0, "no input for a while");

    // A key press starts it again, and it stops at once when the window goes to the background.
    cx.update_window(handle.into(), |_, window, cx| window.input("a", cx))
        .unwrap();
    assert!(renders_in_seconds(cx, 2) > 0);
    VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    pass_frames(cx, handle, FRAMES_PER_SECOND);
    assert!(composer_is_focused(cx));
    assert_eq!(renders_in_seconds(cx, 3), 0, "sent to the background");
}

#[gpui_kit::test]
fn managed_stream_observer_ignores_fade_ticks_and_non_layout_notifications(
    cx: &mut TestAppContext,
) {
    let (tree, conversation_id, reply_id) =
        reply_tree("Initial paragraph.", None, MessageStatus::Streaming);
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view) = mount(cx, state);

    // Settle initial entrance animations and deactivate window so composer caret blinks do not
    // interfere with counting stream-fade redraws.
    VisualTestContext::from_window(handle.into(), cx).deactivate_window();
    pass_frames(cx, handle, FRAMES_PER_SECOND);

    // Push a streaming delta so stream_fade starts its 33 ms tick cycle (`reduced_motion = false`).
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: " More streamed words.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();

    // Observe notifications on TextViewState, MessageScroller, and ShaleRootView directly so
    // we distinguish GPUI's ancestor view repaint from our observer calling `remeasure_items`
    // and `ShaleRootView::cx.notify()`.
    let (managed_state, scroller) = cx.read_entity(&view, |v, _| {
        (
            v.streaming_text_view
                .as_ref()
                .expect("managed streaming TextViewState must exist")
                .state
                .clone(),
            v.scroller.clone(),
        )
    });
    let state_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let scroller_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let root_notifies = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let _subs = cx.update(|cx| {
        let sn = state_notifies.clone();
        let scn = scroller_notifies.clone();
        let rn = root_notifies.clone();
        (
            cx.observe(&managed_state, move |_, _| sn.set(sn.get() + 1)),
            cx.observe(&scroller, move |_, _| scn.set(scn.get() + 1)),
            cx.observe(&view, move |_, _| rn.set(rn.get() + 1)),
        )
    });

    // Direct non-layout notifications on TextViewState (hover, selection drag, fade tick)
    // leave RenderedText unchanged and must trigger zero scroller remeasures or root notifies.
    for _ in 0..10 {
        managed_state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
    }
    assert_eq!(state_notifies.get(), 10);
    assert_eq!(
        scroller_notifies.get(),
        0,
        "non-layout TextViewState notifications must not remeasure MessageScroller"
    );
    assert_eq!(
        root_notifies.get(),
        0,
        "non-layout TextViewState notifications must not notify ShaleRootView"
    );

    // Advancing the simulated clock by one 33 ms STREAM_FADE_TICK wakes the fade timer
    // scheduled during the render above; TextViewState must notify without triggering a
    // MessageScroller remeasure or a ShaleRootView notification.
    let before_fade_state = state_notifies.get();
    cx.executor().advance_clock(Duration::from_millis(33));
    cx.run_until_parked();
    assert!(
        state_notifies.get() > before_fade_state,
        "expected 33 ms stream_fade tick to notify TextViewState"
    );
    assert_eq!(
        scroller_notifies.get(),
        0,
        "33 ms stream_fade tick must not remeasure MessageScroller"
    );
    assert_eq!(
        root_notifies.get(),
        0,
        "33 ms stream_fade tick must not notify ShaleRootView"
    );

    // A genuine StreamDelta whose parse commits MUST still remeasure the row and notify
    // ShaleRootView via the filtered observer.
    let before_delta_root = root_notifies.get();
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: "\n\nAnother paragraph.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        scroller_notifies.get() >= 1,
        "committed StreamDelta parse must remeasure MessageScroller"
    );
    assert!(
        root_notifies.get() > before_delta_root,
        "committed StreamDelta parse must notify ShaleRootView"
    );
}

#[gpui_kit::test]
fn finished_large_reply_retains_text_view_state_and_reuses_it_on_continue_reply(
    cx: &mut TestAppContext,
) {
    // Exceed gpui-kit's 4 KiB synchronous parse threshold so recreating TextViewState would blank.
    let long_body =
        "Long streamed paragraph with enough bytes to exceed four kilobytes.\n".repeat(80);
    assert!(long_body.len() > 4096);

    let (tree, conversation_id, reply_id) = reply_tree("", None, MessageStatus::Streaming);
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view) = mount(cx, state);

    // Stream the >4 KiB body and wait for the background parse to commit.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: long_body.clone(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();

    let (entity_id_before, is_parsing_before) = cx.read_entity(&view, |v, cx| {
        let m = v
            .streaming_text_view
            .as_ref()
            .expect("managed stream view during streaming");
        assert!(m.observer.is_some());
        (m.state.entity_id(), m.state.read(cx).is_parsing())
    });
    assert!(!is_parsing_before);

    // Finish (Cancelled, as when user stops a long reply): TextViewState must be retained with
    // zero blanking and its observer dropped once settled.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id,
                    message_id: reply_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();

    // Reset mounted_once and render a frame to prove message_row.rs mounts the retained entity.
    view.update(cx, |v, _| {
        if let Some(m) = v.streaming_text_view.as_ref() {
            m.mounted_once.set(false);
        }
    });
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();

    cx.read_entity(&view, |v, cx| {
        let m = v
            .streaming_text_view
            .as_ref()
            .expect("TextViewState must be retained across StreamFinished");
        assert_eq!(m.state.entity_id(), entity_id_before);
        assert!(
            m.observer.is_none(),
            "observer must be dropped once finished reply is settled"
        );
        assert!(
            !m.state.read(cx).is_parsing(),
            "retained >4 KiB reply must not blank/reparse on StreamFinished"
        );
        assert!(
            m.mounted_once.get(),
            "message_row must render the retained finished TextViewState"
        );
    });

    // Metadata updates (such as auto-title ConversationUpdated) must not drop the retained entity.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            let mut conv = view
                .state
                .active_tree
                .as_ref()
                .expect("active_tree")
                .conversation()
                .clone();
            conv.title = "Auto-titled conversation".into();
            view.apply_core_event(
                CoreEvent::ConversationUpdated { conversation: conv },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.read_entity(&view, |v, _| {
        let m = v
            .streaming_text_view
            .as_ref()
            .expect("ConversationUpdated without branch change must keep retained view");
        assert_eq!(m.state.entity_id(), entity_id_before);
    });

    // ContinueReply emits an empty StreamDelta followed by resumed chunks: must reuse the exact
    // same TextViewState entity and re-attach the observer cleanly.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: String::new(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: "\nResumed tail.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();

    cx.read_entity(&view, |v, cx| {
        let m = v
            .streaming_text_view
            .as_ref()
            .expect("ContinueReply must reuse retained TextViewState");
        assert_eq!(m.state.entity_id(), entity_id_before);
        assert!(
            m.observer.is_some(),
            "ContinueReply must re-attach the observer"
        );
        assert!(!m.state.read(cx).is_parsing());
        assert!(
            m.state
                .read(cx)
                .rendered_text()
                .source()
                .ends_with("\nResumed tail."),
            "resumed delta must be committed into the reused TextViewState"
        );
    });

    // Back-to-back StreamDelta + StreamFinished (before the background parse commits) must keep
    // observing until the final chunk lands, then automatically drop the observer while retaining
    // the TextViewState.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id: reply_id,
                    text_delta: "\nFinal back-to-back line.".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
            view.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id,
                    message_id: reply_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    cx.run_until_parked();

    cx.read_entity(&view, |v, cx| {
        let m = v
            .streaming_text_view
            .as_ref()
            .expect("retained view after back-to-back StreamFinished");
        assert_eq!(m.state.entity_id(), entity_id_before);
        assert!(
            m.observer.is_none(),
            "settling observer must detach once final parse commits"
        );
        assert!(
            m.state
                .read(cx)
                .rendered_text()
                .source()
                .ends_with("\nFinal back-to-back line."),
            "final back-to-back chunk must be committed"
        );
    });

    // Switching to another conversation clears the retained TextViewState.
    let (other_tree, _, _) = reply_tree("Other chat", None, MessageStatus::Complete);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(other_tree),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    assert!(cx.read_entity(&view, |v, _| v.streaming_text_view.is_none()));
}

#[gpui_kit::test]
fn background_and_multi_window_events_do_not_disrupt_active_stream_and_branch_switches_sync(
    cx: &mut TestAppContext,
) {
    let long_body = "Active window streaming content over four kilobytes.\n".repeat(90);
    let (mut tree_a, conv_a, reply_a) = reply_tree(&long_body, None, MessageStatus::Streaming);
    let prompt_a = tree_a
        .get(reply_a)
        .expect("reply_a")
        .parent_id
        .expect("prompt_a");
    let alt_reply = Message::assistant(
        conv_a,
        Some(prompt_a),
        ProviderKind::OpenAiCompatible,
        "local-model",
        "Alternative completed branch.",
        MessageStatus::Complete,
    );
    let alt_reply_id = alt_reply.id;
    tree_a
        .insert_branches(vec![alt_reply], None)
        .expect("insert alt branch");

    let mut state = ShaleUiState::default();
    state.multi_window_scoped = true;
    state.active_tree = Some(tree_a);
    let (handle, view) = mount(cx, state);
    cx.run_until_parked();

    let entity_id_a = cx.read_entity(&view, |v, _| {
        v.streaming_text_view
            .as_ref()
            .expect("active stream view")
            .state
            .entity_id()
    });

    // Background conversation B events must never reset or replace Window 1's active stream.
    let (tree_b, conv_b, reply_b) = reply_tree("Window 2 chat", None, MessageStatus::Complete);
    let bg_events = [
        CoreEvent::ConversationLoaded {
            tree: Box::new(tree_b.clone()),
        },
        CoreEvent::ConversationCreated {
            request_id: Some(999_999),
            tree: Box::new(tree_b),
        },
        CoreEvent::StreamFinished {
            conversation_id: conv_b,
            message_id: reply_b,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        },
        CoreEvent::StreamError {
            conversation_id: conv_b,
            message_id: reply_b,
            error: "bg err".into(),
            error_kind: None,
            usage: None,
        },
        CoreEvent::StreamTextWasReasoning {
            conversation_id: conv_b,
            message_id: reply_b,
            content_start: 0,
        },
        CoreEvent::MessageDeleted {
            conversation_id: conv_b,
            message_id: reply_b,
            active_leaf: None,
        },
        CoreEvent::ConversationDeleted {
            conversation_id: conv_b,
        },
    ];
    for event in bg_events {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.apply_core_event(event, window, cx);
            });
        })
        .unwrap();
        cx.read_entity(&view, |v, _| {
            let m = v
                .streaming_text_view
                .as_ref()
                .expect("background/other-window event must not clear active stream view");
            assert_eq!(m.state.entity_id(), entity_id_a);
            assert!(m.observer.is_some());
        });
    }

    // Optimistic switch_branch away from the streaming branch clears streaming_text_view.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.switch_branch(conv_a, reply_a, 1, window, cx);
        });
    })
    .unwrap();
    assert!(
        cx.read_entity(&view, |v, _| v.streaming_text_view.is_none()),
        "switching branch off streaming message must clear streaming_text_view"
    );

    // Optimistic select_branch_node back onto the streaming branch re-adopts it.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.select_branch_node(conv_a, reply_a, window, cx);
        });
    })
    .unwrap();
    assert_eq!(
        cx.read_entity(&view, |v, _| {
            v.streaming_text_view.as_ref().map(|m| m.message_id)
        }),
        Some(reply_a),
        "selecting streaming branch node must re-adopt streaming_text_view"
    );

    // CoreEvent::BranchesAdded switching active_leaf off the streaming branch clears it.
    let third_reply = Message::assistant(
        conv_a,
        Some(prompt_a),
        ProviderKind::OpenAiCompatible,
        "local-model",
        "Third branch leaf.",
        MessageStatus::Complete,
    );
    let third_id = third_reply.id;
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::BranchesAdded {
                    conversation_id: conv_a,
                    messages: vec![third_reply],
                    active_leaf: Some(third_id),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    assert!(
        cx.read_entity(&view, |v, _| v.streaming_text_view.is_none()),
        "BranchesAdded changing active_leaf off streaming message must clear streaming_text_view"
    );

    // Switch back to streaming branch and verify deleting that message clears streaming_text_view.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.select_branch_node(conv_a, reply_a, window, cx);
        });
    })
    .unwrap();
    assert!(cx.read_entity(&view, |v, _| v.streaming_text_view.is_some()));

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::MessageDeleted {
                    conversation_id: conv_a,
                    message_id: reply_a,
                    active_leaf: Some(alt_reply_id),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();
    assert!(
        cx.read_entity(&view, |v, _| v.streaming_text_view.is_none()),
        "MessageDeleted removing the managed message must clear streaming_text_view"
    );
}
