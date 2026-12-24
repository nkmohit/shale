use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::Root;
use gpui_kit::{AppContext as _, Entity, px};
use gpui_kit::{TestAppContext, WindowVisibility, size};

use crate::state::ShaleUiState;

use super::{RssVisibilityCallback, ShaleRootView};

fn open_test_view(
    cx: &mut TestAppContext,
    state: ShaleUiState,
    width: f32,
    visibility_log: Arc<Mutex<Vec<bool>>>,
) -> (gpui_kit::WindowHandle<Root>, Entity<ShaleRootView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::register_keybindings(cx);
    });
    let cb: RssVisibilityCallback = Arc::new(move |visible| {
        visibility_log.lock().unwrap().push(visible);
    });
    let mut mounted = None;
    let handle = cx.open_window(size(px(width), px(900.)), |window, cx| {
        let view = cx.new(|cx| {
            ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx)
                .with_rss_visibility_callback(cb)
        });
        mounted = Some(view.clone());
        Root::new(view, window, cx)
    });
    (handle, mounted.expect("root view mounted"))
}

#[gpui_kit::test]
fn inactive_hidden_or_disabled_perf_chip_triggers_zero_rss_notifies(cx: &mut TestAppContext) {
    let visibility_log = Arc::new(Mutex::new(Vec::new()));
    let (handle, view) =
        open_test_view(cx, ShaleUiState::default(), 1440.0, visibility_log.clone());

    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);
    let _obs = cx.update(|cx| {
        cx.observe(&view, move |_, _| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    // Activate window while perf chip is OFF (default).
    cx.update_window(handle.into(), |_, window, _| {
        window.activate_window();
    })
    .unwrap();
    cx.run_until_parked();

    notify_count.store(0, Ordering::SeqCst);
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(window.is_window_active());
        assert!(!view.read(cx).is_live_rss_visible(window));
        let notified = view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.0, window, cx));
        assert!(!notified);
        assert_eq!(view.read(cx).state().perf.rss_mb, 0.0);
    })
    .unwrap();
    assert_eq!(
        notify_count.load(Ordering::SeqCst),
        0,
        "RSS update with perf chip disabled must never invoke cx.notify()"
    );
    assert!(visibility_log.lock().unwrap().is_empty());

    // Enable perf chip while window is active & visible -> callback sees true, RSS updates trigger notify.
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.set_show_perf_chip(true, window, cx));
        assert!(view.read(cx).is_live_rss_visible(window));
    })
    .unwrap();
    assert_eq!(*visibility_log.lock().unwrap(), vec![true]);

    notify_count.store(0, Ordering::SeqCst);
    cx.update_window(handle.into(), |_, window, cx| {
        // Delta >= 0.1 MiB updates state and notifies once.
        assert!(view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.5, window, cx)));
        assert!((view.read(cx).state().perf.rss_mb - 64.5).abs() < 1e-4);
        // Sub-threshold delta (< 0.1 MiB) does not notify.
        assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(64.54, window, cx)));
    })
    .unwrap();
    assert_eq!(notify_count.load(Ordering::SeqCst), 1);

    // Hide / minimize window -> visibility callback receives false, RSS updates produce 0 notifies.
    cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Hidden);
    assert_eq!(*visibility_log.lock().unwrap(), vec![true, false]);

    notify_count.store(0, Ordering::SeqCst);
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).is_live_rss_visible(window));
        assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(92.0, window, cx)));
        assert!((view.read(cx).state().perf.rss_mb - 64.5).abs() < 1e-4);
    })
    .unwrap();
    assert_eq!(
        notify_count.load(Ordering::SeqCst),
        0,
        "hidden/minimized window must receive zero cx.notify() wakeups from RSS updates"
    );

    // Restore window visibility -> callback receives true, RSS updates resume cleanly.
    cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Visible);
    assert_eq!(*visibility_log.lock().unwrap(), vec![true, false, true]);

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(view.update(cx, |v, cx| v.apply_rss_mb_if_visible(92.0, window, cx)));
        assert!((view.read(cx).state().perf.rss_mb - 92.0).abs() < 1e-4);
    })
    .unwrap();
    assert_eq!(notify_count.load(Ordering::SeqCst), 1);

    // Resize below ultra-compact titlebar width (perf chip hidden) -> pauses RSS updates.
    cx.simulate_window_resize(handle.into(), size(px(900.), px(900.)));
    assert_eq!(
        *visibility_log.lock().unwrap(),
        vec![true, false, true, false]
    );

    notify_count.store(0, Ordering::SeqCst);
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).is_live_rss_visible(window));
        assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(110.0, window, cx)));
    })
    .unwrap();
    assert_eq!(notify_count.load(Ordering::SeqCst), 0);

    // Widen back above breakpoint -> resumes.
    cx.simulate_window_resize(handle.into(), size(px(1200.), px(900.)));
    assert_eq!(
        *visibility_log.lock().unwrap(),
        vec![true, false, true, false, true]
    );

    // Open and focus a second window -> primary window loses OS focus -> pauses RSS updates.
    let secondary_log = Arc::new(Mutex::new(Vec::new()));
    let (handle2, _view2) = open_test_view(cx, ShaleUiState::default(), 1200.0, secondary_log);
    cx.update_window(handle2.into(), |_, window, _| {
        window.activate_window();
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        *visibility_log.lock().unwrap(),
        vec![true, false, true, false, true, false]
    );

    notify_count.store(0, Ordering::SeqCst);
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).is_live_rss_visible(window));
        assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(128.0, window, cx)));
    })
    .unwrap();
    assert_eq!(
        notify_count.load(Ordering::SeqCst),
        0,
        "unfocused window must receive zero cx.notify() wakeups from RSS updates"
    );
}

/// Delivers simulated frames until none is requested, returning how many ran.
/// Stops at a limit, because a running sampler requests the next frame every time.
fn frames_until_idle(
    handle: gpui_kit::WindowHandle<Root>,
    limit: usize,
    cx: &mut TestAppContext,
) -> usize {
    cx.update_window(handle.into(), |_, window, cx| {
        (0..limit)
            .take_while(|_| window.simulate_next_frame(cx) > 0)
            .count()
    })
    .unwrap()
}

#[gpui_kit::test]
fn frame_sampler_requests_no_frames_while_unfocused_or_hidden(cx: &mut TestAppContext) {
    const LIMIT: usize = 20;
    let mut state = ShaleUiState::default();
    state.show_perf_chip = true;
    let (handle, view) = open_test_view(cx, state, 1440.0, Arc::default());
    let (other, _other_view) = open_test_view(cx, ShaleUiState::default(), 1440.0, Arc::default());
    let focus = |window: gpui_kit::WindowHandle<Root>, cx: &mut TestAppContext| {
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
    };
    let frame_requested = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.simulate_next_frame(cx) > 0
        })
        .unwrap()
    };

    focus(handle, cx);
    assert!(frame_requested(cx), "a focused chip measures frames");
    cx.update_window(handle.into(), |_, _, cx| {
        view.update(cx, |view, cx| {
            let start = std::time::Instant::now();
            view.record_frame_timestamp(start, cx);
            view.record_frame_timestamp(start + Duration::from_micros(16_667), cx);
            assert!(view.state().perf.fps.is_some());
        });
    })
    .unwrap();

    // Visible, but another window has the focus: at most the frame already requested runs.
    focus(other, cx);
    assert!(frames_until_idle(handle, LIMIT, cx) <= 1);
    assert_eq!(frames_until_idle(handle, LIMIT, cx), 0);
    cx.read(|cx| assert_eq!(view.read(cx).state().perf.fps, None));

    focus(handle, cx);
    assert!(frame_requested(cx), "measuring resumes with the focus");

    cx.simulate_window_visibility_change(handle.into(), WindowVisibility::Hidden);
    assert!(frames_until_idle(handle, LIMIT, cx) <= 1);
    assert_eq!(frames_until_idle(handle, LIMIT, cx), 0);
}

#[gpui_kit::test]
fn standalone_quick_ask_window_never_activates_live_rss(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::register_keybindings(cx);
    });
    let visibility_log = Arc::new(Mutex::new(Vec::new()));
    let log_clone = Arc::clone(&visibility_log);
    let cb: RssVisibilityCallback = Arc::new(move |visible| {
        log_clone.lock().unwrap().push(visible);
    });

    let mut mounted = None;
    let handle = cx.open_window(size(px(1200.), px(420.)), |window, cx| {
        let mut state = ShaleUiState::default();
        state.show_perf_chip = true;
        let view = cx.new(|cx| {
            ShaleRootView::quick_ask_window(state, Arc::new(|_| {}), window, cx)
                .with_rss_visibility_callback(cb)
        });
        mounted = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = mounted.expect("quick ask view mounted");

    cx.update_window(handle.into(), |_, window, _| {
        window.activate_window();
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(window.is_window_active());
        assert!(!view.read(cx).is_live_rss_visible(window));
        assert!(!view.update(cx, |v, cx| v.apply_rss_mb_if_visible(75.0, window, cx)));
    })
    .unwrap();
    assert!(visibility_log.lock().unwrap().is_empty());
}
