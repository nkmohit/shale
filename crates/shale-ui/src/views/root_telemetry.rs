//! Memory use, frame times and the timer of the notifications.

use std::time::Duration;

use gpui_kit::{Context, Window};

use crate::bench_probe::{
    NativeLatencyBenchConfig, NativeLatencyCompleteCallback, NativeLatencyProbe,
};

use super::{FRAME_SAMPLER_SETTLE_FRAMES, RssVisibilityCallback, ShaleRootView, titlebar};

impl ShaleRootView {
    /// Minimum MiB delta required before an incoming RSS sample triggers a UI repaint.
    pub const RSS_UPDATE_THRESHOLD_MIB: f32 = 0.1;

    /// Registers a callback invoked whenever this window's live-RSS indicator transitions
    /// between actively visible (`true`) and hidden/inactive (`false`).
    #[must_use]
    pub fn with_rss_visibility_callback(mut self, callback: RssVisibilityCallback) -> Self {
        if self.live_rss_visible {
            callback(true);
        }
        self.on_rss_visibility_change = Some(callback);
        self
    }

    /// Returns whether this window is currently focused, visible, wide enough to display
    /// the titlebar performance chip, and has the performance chip enabled.
    #[must_use]
    pub fn is_live_rss_visible(&self, window: &Window) -> bool {
        !self.state.standalone_quick_ask
            && self.state.show_perf_chip
            && window.is_window_active()
            && window.is_visible()
            && f32::from(window.viewport_size().width) / self.state.ui_font_scale.max(1.0)
                >= titlebar::ULTRA_COMPACT_TITLEBAR_WIDTH
    }

    /// Synchronizes cached live-RSS visibility state and notifies the host callback only on transitions.
    pub(crate) fn sync_live_rss_visibility(&mut self, window: &Window) {
        let visible = self.is_live_rss_visible(window);
        if visible != self.live_rss_visible {
            self.live_rss_visible = visible;
            if let Some(cb) = &self.on_rss_visibility_change {
                cb(visible);
            }
        }
    }

    /// Applies an updated process RSS measurement (in MiB) only when this window is actively
    /// displaying the live performance chip and the delta meets [`Self::RSS_UPDATE_THRESHOLD_MIB`].
    ///
    /// Returns `true` if `cx.notify()` was invoked. When inactive, minimized/hidden, or when
    /// the perf chip is disabled/collapsed, this performs zero state writes and zero repaints.
    pub fn apply_rss_mb_if_visible(
        &mut self,
        rss_mb: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_live_rss_visibility(window);
        if !rss_mb.is_finite() || rss_mb <= 0.0 || !self.live_rss_visible {
            return false;
        }
        if (self.state.perf.rss_mb - rss_mb).abs() < Self::RSS_UPDATE_THRESHOLD_MIB {
            return false;
        }
        self.state.perf.rss_mb = rss_mb;
        self.frame_sampler_redraw = true;
        cx.notify();
        true
    }

    /// Attaches an opt-in native-window keystroke-to-present and 10k-message scroll
    /// presentation probe (`#362`). Normal non-benchmark launches never call this and
    /// incur zero runtime overhead.
    pub fn attach_native_latency_probe(
        &mut self,
        config: NativeLatencyBenchConfig,
        on_complete: NativeLatencyCompleteCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let probe = NativeLatencyProbe::new(config, on_complete);
        probe.maybe_start_if_dataset_ready(
            &cx.entity().downgrade(),
            self.state.active_message_count(),
            window,
        );
        self.latency_probe = Some(probe);
        cx.notify();
    }

    /// Returns `true` when an attached native latency probe has completed all phases.
    #[must_use]
    pub fn is_native_latency_probe_completed(&self) -> bool {
        self.latency_probe
            .as_ref()
            .is_some_and(NativeLatencyProbe::is_completed)
    }

    /// Returns `true` if an opt-in native latency probe is currently attached.
    #[must_use]
    pub fn has_native_latency_probe(&self) -> bool {
        self.latency_probe.is_some()
    }

    /// Updates whether the titlebar performance chip is shown, persists preferences,
    /// and starts or stops live GPUI frame-interval sampling accordingly.
    pub fn set_show_perf_chip(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.state.show_perf_chip = show;
        self.sync_live_rss_visibility(window);
        self.sync_frame_sampler(window, cx);
        self.persist_preferences();
        cx.notify();
    }

    /// Starts or stops the `window.on_next_frame` frame-interval sampler based on
    /// whether the user can currently watch the performance chip in this window
    /// ([`Self::is_live_rss_visible`]). Otherwise no frame callbacks are scheduled and
    /// stale samples are cleared, so the gap is not measured as one slow frame.
    ///
    /// A pending `on_next_frame` callback makes the window produce a frame, so the sampler
    /// stops after [`FRAME_SAMPLER_SETTLE_FRAMES`] frames without a redraw. The next render
    /// starts it again (see [`Self::note_render_for_frame_sampler`]).
    pub(crate) fn sync_frame_sampler(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live_rss_visible(window) {
            // One last repaint, so that an unfocused window does not keep showing an old rate.
            if self.state.perf.fps.is_some() {
                cx.notify();
            }
            self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
            self.frame_sampler_scheduled = false;
            self.frame_sampler_redraw = false;
            self.frame_timing.reset();
            self.state.perf.fps = None;
            self.state.perf.frame_time_ms = None;
            self.state.perf.p95_frame_ms = None;
            return;
        }
        if self.frame_sampler_scheduled {
            return;
        }
        self.frame_sampler_scheduled = true;
        self.frame_sampler_idle_frames = 0;
        self.frame_sampler_generation = self.frame_sampler_generation.wrapping_add(1);
        let generation = self.frame_sampler_generation;
        self.schedule_next_frame_sample(generation, window, cx);
    }

    /// Keeps the frame sampler running, or resumes it, because the view is being drawn.
    ///
    /// Renders that only update the chip do not count. Otherwise a readout that keeps changing
    /// would keep the sampler, and with it the window, awake forever.
    pub(super) fn note_render_for_frame_sampler(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::take(&mut self.frame_sampler_redraw) || !self.is_live_rss_visible(window) {
            return;
        }
        self.frame_sampler_idle_frames = 0;
        self.sync_frame_sampler(window, cx);
    }

    fn schedule_next_frame_sample(
        &self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, app| {
            let _ = weak.update(app, |this, cx| {
                this.on_frame_tick(generation, std::time::Instant::now(), window, cx);
            });
        });
    }

    /// Processes a single frame timestamp from the active `on_next_frame` loop.
    fn on_frame_tick(
        &mut self,
        generation: u64,
        now: std::time::Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.show_perf_chip || generation != self.frame_sampler_generation {
            return;
        }
        self.record_frame_timestamp(now, cx);
        self.frame_sampler_idle_frames = self.frame_sampler_idle_frames.saturating_add(1);
        if self.frame_sampler_idle_frames >= FRAME_SAMPLER_SETTLE_FRAMES {
            self.frame_sampler_scheduled = false;
            self.frame_timing.pause();
            return;
        }
        self.schedule_next_frame_sample(generation, window, cx);
    }

    /// Feeds a measured frame timestamp into the rolling frame-timing tracker and
    /// publishes updated FPS / frame-time metrics to [`PerfMetrics`] when due.
    pub fn record_frame_timestamp(&mut self, now: std::time::Instant, cx: &mut Context<Self>) {
        if !self.state.show_perf_chip {
            return;
        }
        if self.frame_timing.record_frame_at(now)
            && self
                .frame_timing
                .should_publish(now, std::time::Duration::from_millis(250))
        {
            let (fps, avg_ms, p95_ms) = self.frame_timing.snapshot();
            let changed = self.state.perf.fps.map(f32::round) != fps.map(f32::round)
                || self.state.perf.fps.is_none() != fps.is_none();
            self.state.perf.fps = fps;
            self.state.perf.frame_time_ms = avg_ms;
            self.state.perf.p95_frame_ms = p95_ms;
            if changed {
                self.frame_sampler_redraw = true;
                cx.notify();
            }
        }
    }

    /// Ensures the single lightweight GPUI toast-expiry timer is running whenever any active
    /// toast has a finite auto-dismiss countdown, and tears it down once none remain.
    ///
    /// Countdowns are suspended while the window is inactive or a toast has keyboard focus, so a
    /// message cannot expire while the user is away from it or reaching for it.
    pub(crate) fn ensure_toast_timer(&mut self, cx: &mut Context<Self>) {
        if self.state.window_inactive || !self.state.has_expiring_notifications() {
            self.toast_timer_task = None;
            return;
        }
        if self.toast_timer_task.is_some() {
            return;
        }
        const TICK_MS: u64 = 250;
        let window_handle = self.window_handle;
        self.toast_timer_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(TICK_MS))
                    .await;
                let keep_running = window_handle
                    .update(cx, |_, window, cx| {
                        this.update(cx, |view, cx| {
                            if view.toast_has_focus(window) {
                                return true;
                            }
                            let dismissed = view.state.advance_notification_timers(TICK_MS);
                            let still_expiring = view.state.has_expiring_notifications();
                            if !still_expiring {
                                view.toast_timer_task = None;
                            }
                            if dismissed {
                                cx.notify();
                            }
                            still_expiring
                        })
                        .unwrap_or_default()
                    })
                    .unwrap_or_default();
                if !keep_running {
                    break;
                }
            }
        }));
    }
}
