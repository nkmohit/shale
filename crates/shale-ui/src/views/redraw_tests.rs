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
