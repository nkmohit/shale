//! Opt-in native-window keystroke-to-present and 10k-message scroll frame-presentation
//! instrumentation for Shale (`#362`).
//!
//! Zero overhead in normal launches: [`ShaleRootView`] holds an `Option<NativeLatencyProbe>`
//! which remains `None` unless explicitly enabled via benchmark configuration. When `None`,
//! no `canvas` probes, no `on_next_frame` chains, no timers, and no extra timestamps run.
//!
//! Measurement design (same monotonic [`std::time::Instant`] clock domain throughout):
//! 1. **Keystroke-to-present** (default 20 ordinary single-character keystrokes):
//!    - Records `input_received_at = Instant::now()` when the keystroke is dispatched into
//!      the focused composer (`Window::dispatch_keystroke`, with transparent fallback tracking).
//!    - Correlates each keystroke with the **first frame whose paint visibly contains the
//!      expected updated composer text**, ignoring unrelated intermediate paints.
//!    - Records CPU-only `cpu_dispatch_ms` and `frame_cpu_ms`, `input_to_paint_ms` (right
//!      before GPU `window.present()`), and `input_to_present_ms` (first post-present
//!      compositor `on_next_frame` boundary after `window.present()` completes).
//!    - Verifies that all typed characters appeared in exact order.
//! 2. **Discrete one-page scroll** (default 30 one-page scroll inputs):
//!    - Dispatches discrete one-page [`gpui_kit::ScrollEvent`] inputs against the measured
//!      thread viewport bounds, reversing direction cleanly near thread boundaries so every
//!      step produces a real scroll change.
//!    - Correlates each step with the first frame whose paint reflects the updated
//!      `MessageScrollerState::logical_scroll_top()`.
//! 3. **Continuous uninterrupted scroll** (default 120 consecutive frames):
//!    - Driven back-to-back on every `window.on_next_frame` tick with **zero idle gaps**.
//!    - Measures consecutive active frame presentation intervals separately from CPU-only
//!      render+paint durations, and explicitly identifies every active stall exceeding
//!      `stall_threshold_ms` (default 12.0 ms) or the display refresh frame budget.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{
    App, Bounds, Keystroke, ListOffset, Modifiers, Pixels, PlatformInput, ScrollDelta, ScrollEvent,
    ScrollSource, TouchPhase, WeakEntity, Window, point, px,
};
use serde::{Deserialize, Serialize};

use crate::views::ShaleRootView;

/// Schema version for serialized [`NativeLatencyCapture`] JSON payloads.
pub const NATIVE_LATENCY_SCHEMA_VERSION: u32 = 1;

/// Default number of single-character keystroke samples (matches #362).
pub const DEFAULT_KEYSTROKE_SAMPLES: usize = 20;

/// Default number of warmup keystrokes executed before measured keystrokes.
pub const DEFAULT_KEYSTROKE_WARMUP: usize = 4;

/// Default number of discrete one-page scroll inputs (matches #362).
pub const DEFAULT_DISCRETE_SCROLL_STEPS: usize = 30;

/// Default number of warmup scroll steps to settle transitions before measured scroll phases.
pub const DEFAULT_SCROLL_WARMUP_STEPS: usize = 4;

/// Default number of uninterrupted consecutive frames driven during continuous scroll.
pub const DEFAULT_CONTINUOUS_SCROLL_FRAMES: usize = 120;

/// Default vertical pixel step per frame during uninterrupted continuous scroll.
pub const DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME: f32 = 48.0;

/// Default non-harmonic delay (ms) between discrete inputs so native runs sample realistic
/// phases across both 60 Hz (16.67 ms) and 120 Hz (8.33 ms) display cycles without
/// phase-locking to VSync. Set to `0` in fast deterministic headless tests.
pub const DEFAULT_DISCRETE_INPUT_GAP_MS: u64 = 13;

/// Default active-stall threshold in ms (aligned with `DesktopBudgets::scroll_frame_p95_ms`).
pub const DEFAULT_STALL_THRESHOLD_MS: f64 = 12.0;

/// Default maximum frames to wait for a single input correlation before recording a timeout.
pub const DEFAULT_MAX_WAIT_FRAMES_PER_INPUT: usize = 60;

/// Maximum number of individual active stall records retained in [`ContinuousScrollCapture`].
const MAX_RECORDED_ACTIVE_STALLS: usize = 64;

/// Deterministic ordinary lowercase character stream (no slash/mention/shortcut triggers).
const KEYSTROKE_ALPHABET: &[u8] = b"shalebenchmarklatencytest0123456789";

/// Warmup character stream discarded prior to measured keystrokes.
const KEYSTROKE_WARMUP_ALPHABET: &[u8] = b"warmupkeystrokes";

/// Callback invoked once when [`NativeLatencyProbe`] completes all measurement phases.
pub type NativeLatencyCompleteCallback = Arc<dyn Fn(NativeLatencyCapture) + Send + Sync>;

/// Opt-in configuration driving [`NativeLatencyProbe`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyBenchConfig {
    /// Number of measured single-character ordinary keystrokes (default: `20`).
    #[serde(default = "default_keystroke_samples")]
    pub keystroke_samples: usize,
    /// Number of discarded warmup keystrokes (default: `4`).
    #[serde(default = "default_keystroke_warmup")]
    pub keystroke_warmup: usize,
    /// Number of measured discrete one-page scroll inputs (default: `30`).
    #[serde(default = "default_discrete_scroll_steps")]
    pub discrete_scroll_steps: usize,
    /// Number of discarded warmup scroll steps before measured scrolling (default: `4`).
    #[serde(default = "default_scroll_warmup_steps")]
    pub scroll_warmup_steps: usize,
    /// Number of consecutive actively-driven frames in the uninterrupted scroll burst (default: `120`).
    #[serde(default = "default_continuous_scroll_frames")]
    pub continuous_scroll_frames: usize,
    /// Vertical scroll delta in logical pixels per continuous-scroll frame (default: `48.0`).
    #[serde(default = "default_continuous_scroll_px_per_frame")]
    pub continuous_scroll_px_per_frame: f32,
    /// Minimum active thread message count required before measurements begin (default: `1`).
    #[serde(default = "default_min_messages")]
    pub min_messages: usize,
    /// Delay in ms between consecutive discrete inputs (`0` = step immediately on next frame).
    #[serde(default = "default_discrete_input_gap_ms")]
    pub discrete_input_gap_ms: u64,
    /// Active continuous-scroll interval threshold in ms above which a frame is flagged as a stall.
    #[serde(default = "default_stall_threshold_ms")]
    pub stall_threshold_ms: f64,
    /// Maximum frames to wait for a single input's visible paint correlation (default: `60`).
    #[serde(default = "default_max_wait_frames_per_input")]
    pub max_wait_frames_per_input: usize,
}

const fn default_keystroke_samples() -> usize {
    DEFAULT_KEYSTROKE_SAMPLES
}

const fn default_keystroke_warmup() -> usize {
    DEFAULT_KEYSTROKE_WARMUP
}

const fn default_discrete_scroll_steps() -> usize {
    DEFAULT_DISCRETE_SCROLL_STEPS
}

const fn default_scroll_warmup_steps() -> usize {
    DEFAULT_SCROLL_WARMUP_STEPS
}

const fn default_continuous_scroll_frames() -> usize {
    DEFAULT_CONTINUOUS_SCROLL_FRAMES
}

const fn default_continuous_scroll_px_per_frame() -> f32 {
    DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME
}

const fn default_min_messages() -> usize {
    1
}

const fn default_discrete_input_gap_ms() -> u64 {
    DEFAULT_DISCRETE_INPUT_GAP_MS
}

const fn default_stall_threshold_ms() -> f64 {
    DEFAULT_STALL_THRESHOLD_MS
}

const fn default_max_wait_frames_per_input() -> usize {
    DEFAULT_MAX_WAIT_FRAMES_PER_INPUT
}

impl Default for NativeLatencyBenchConfig {
    fn default() -> Self {
        Self {
            keystroke_samples: DEFAULT_KEYSTROKE_SAMPLES,
            keystroke_warmup: DEFAULT_KEYSTROKE_WARMUP,
            discrete_scroll_steps: DEFAULT_DISCRETE_SCROLL_STEPS,
            scroll_warmup_steps: DEFAULT_SCROLL_WARMUP_STEPS,
            continuous_scroll_frames: DEFAULT_CONTINUOUS_SCROLL_FRAMES,
            continuous_scroll_px_per_frame: DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME,
            min_messages: default_min_messages(),
            discrete_input_gap_ms: DEFAULT_DISCRETE_INPUT_GAP_MS,
            stall_threshold_ms: DEFAULT_STALL_THRESHOLD_MS,
            max_wait_frames_per_input: DEFAULT_MAX_WAIT_FRAMES_PER_INPUT,
        }
    }
}

impl NativeLatencyBenchConfig {
    /// Returns a sanitized copy with positive finite bounds so malformed overrides
    /// cannot deadlock or divide by zero.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.keystroke_samples = self.keystroke_samples.max(1);
        self.discrete_scroll_steps = self.discrete_scroll_steps.max(1);
        self.continuous_scroll_frames = self.continuous_scroll_frames.max(2);
        if !self.continuous_scroll_px_per_frame.is_finite()
            || self.continuous_scroll_px_per_frame <= 0.0
        {
            self.continuous_scroll_px_per_frame = DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME;
        }
        if !self.stall_threshold_ms.is_finite() || self.stall_threshold_ms <= 0.0 {
            self.stall_threshold_ms = DEFAULT_STALL_THRESHOLD_MS;
        }
        self.max_wait_frames_per_input = self.max_wait_frames_per_input.max(4);
        self
    }
}

/// Single correlated input-to-paint / input-to-present latency sample recorded in the
/// same [`std::time::Instant`] monotonic clock domain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencySample {
    /// 0-based sample index within its phase.
    pub index: usize,
    /// Synchronous CPU duration (ms) spent inside input dispatch.
    pub cpu_dispatch_ms: f64,
    /// CPU-only GPUI render + layout + paint duration (ms) of the first correlated frame.
    pub frame_cpu_ms: f64,
    /// Delay (ms) from input receipt to the end of `paint()` of the first frame visibly
    /// containing the expected state change (immediately prior to GPU `window.present()`).
    pub input_to_paint_ms: f64,
    /// Delay (ms) from input receipt to the first post-present compositor `on_next_frame`
    /// boundary after the correlated frame's `window.present()` completed.
    pub input_to_present_ms: f64,
    /// Number of unrelated frames painted between input receipt and the first correlated frame.
    pub skipped_unrelated_frames: usize,
    /// `true` if the expected visible change was verified in a painted frame.
    pub correlated: bool,
    /// Human-readable detail (typed character or `before_ix->after_ix` scroll transition).
    pub detail: String,
}

/// Individual active stall detected during uninterrupted continuous scrolling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveScrollStall {
    /// 0-based active interval index inside the uninterrupted continuous-scroll burst.
    pub frame_index: usize,
    /// Wall-clock frame presentation interval (ms) between consecutive actively-driven frames.
    pub interval_ms: f64,
    /// CPU-only render+paint time (ms) of this frame (distinguishes CPU vs GPU/VSync stalls).
    pub frame_cpu_ms: f64,
    /// Top visible message index in the thread when this frame painted.
    pub scroll_top_item_ix: usize,
}

/// Continuous uninterrupted scroll pacing capture (strictly excludes pre/post idle gaps).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContinuousScrollCapture {
    /// Total consecutive frames actively driven in the burst.
    pub frames_driven: usize,
    /// Consecutive actively-driven frame presentation intervals in ms (zero idle gaps).
    pub frame_intervals_ms: Vec<f64>,
    /// CPU-only render+paint durations in ms per actively-driven frame (kept separate).
    pub frame_cpu_ms: Vec<f64>,
    /// Active stall threshold in ms (default 12.0 ms).
    pub stall_threshold_ms: f64,
    /// Display-refresh-derived dropped-frame threshold in ms (`1.5 * refresh_interval_ms`, or
    /// `1.5 * 8.333 ms = 12.5 ms` fallback when display refresh rate is unavailable).
    pub dropped_frame_threshold_ms: f64,
    /// Count of active intervals exceeding `stall_threshold_ms`.
    pub stalls_over_threshold: usize,
    /// Count of active intervals exceeding `dropped_frame_threshold_ms`.
    pub estimated_dropped_frames: usize,
    /// Number of frames where `logical_scroll_top` visibly changed during the burst.
    pub scroll_position_changes: usize,
    /// Up to 64 active stalls above `stall_threshold_ms` for root-cause diagnosis.
    pub active_stalls: Vec<ActiveScrollStall>,
}

/// Complete native-window latency and frame-presentation capture emitted by [`ShaleRootView`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeLatencyCapture {
    pub schema_version: u32,
    pub clock_domain: String,
    pub present_boundary_method: String,
    pub platform: String,
    pub arch: String,
    pub build_profile: String,
    pub message_count: usize,
    pub viewport_width_px: f32,
    pub viewport_height_px: f32,
    pub display_refresh_interval_ms: Option<f64>,
    pub display_refresh_hz: Option<f64>,
    pub keystroke_dispatch_mode: String,
    pub scroll_dispatch_mode: String,
    pub config: NativeLatencyBenchConfig,
    pub expected_typed_text: String,
    pub observed_typed_text: String,
    pub characters_in_order: bool,
    pub keystroke_samples: Vec<NativeLatencySample>,
    pub discrete_scroll_samples: Vec<NativeLatencySample>,
    pub continuous_scroll: ContinuousScrollCapture,
}

#[derive(Debug, Clone)]
enum PendingCorrelation {
    Keystroke {
        index: usize,
        is_warmup: bool,
        ch: char,
        expected_text: String,
        input_received_at: Instant,
        cpu_dispatch_ms: f64,
        paint_committed_at: Option<Instant>,
        frame_cpu_ms: f64,
        skipped_unrelated_frames: usize,
        wait_frames: usize,
    },
    DiscreteScroll {
        index: usize,
        is_warmup: bool,
        before_top: ListOffset,
        after_top: Option<ListOffset>,
        input_received_at: Instant,
        cpu_dispatch_ms: f64,
        paint_committed_at: Option<Instant>,
        frame_cpu_ms: f64,
        skipped_unrelated_frames: usize,
        wait_frames: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStage {
    WaitingForDataset,
    FocusComposer,
    KeystrokeWarmup { next_idx: usize },
    ClearComposerAfterWarmup,
    KeystrokeMeasured { next_idx: usize },
    ScrollWarmup { next_idx: usize },
    DiscreteScrollMeasured { next_idx: usize },
    PrepareContinuousScroll,
    ContinuousScroll { frames_completed: usize },
    Completed,
}

/// Pure in-window state shared between [`ShaleRootView`] and its opt-in paint probe canvas.
struct ProbeShared {
    config: NativeLatencyBenchConfig,
    stage: ProbeStage,
    scheduled_frame: bool,
    waiting_gap_timer: bool,
    thread_viewport_bounds: Option<Bounds<Pixels>>,
    current_render_started_at: Option<Instant>,
    last_frame_cpu_ms: f64,
    last_scroll_top: Option<ListOffset>,
    scroll_direction_up: bool,
    expected_typed_text: String,
    observed_typed_text: String,
    keystroke_used_fallback: bool,
    scroll_used_fallback: bool,
    pending: Option<PendingCorrelation>,
    keystroke_samples: Vec<NativeLatencySample>,
    discrete_scroll_samples: Vec<NativeLatencySample>,
    // Continuous scroll tracking (strictly active-burst only; zero idle gaps)
    continuous_prev_frame_at: Option<Instant>,
    continuous_prev_scroll_top: Option<ListOffset>,
    continuous_intervals_ms: Vec<f64>,
    continuous_cpu_ms: Vec<f64>,
    continuous_scroll_changes: usize,
    continuous_stalls_over_threshold: usize,
    continuous_estimated_dropped: usize,
    continuous_active_stalls: Vec<ActiveScrollStall>,
    // Captured environment metadata
    display_refresh_interval_ms: Option<f64>,
    display_refresh_hz: Option<f64>,
    viewport_width_px: f32,
    viewport_height_px: f32,
    message_count: usize,
    on_complete: Option<NativeLatencyCompleteCallback>,
}

/// Opt-in native-window latency & scroll frame-presentation probe attached to [`ShaleRootView`].
pub struct NativeLatencyProbe {
    shared: Rc<RefCell<ProbeShared>>,
}

impl NativeLatencyProbe {
    /// Creates a new opt-in latency probe.
    #[must_use]
    pub fn new(
        config: NativeLatencyBenchConfig,
        on_complete: NativeLatencyCompleteCallback,
    ) -> Self {
        let config = config.sanitized();
        let keystroke_cap = config.keystroke_samples;
        let discrete_cap = config.discrete_scroll_steps;
        let cont_cap = config.continuous_scroll_frames;

        Self {
            shared: Rc::new(RefCell::new(ProbeShared {
                config,
                stage: ProbeStage::WaitingForDataset,
                scheduled_frame: false,
                waiting_gap_timer: false,
                thread_viewport_bounds: None,
                current_render_started_at: None,
                last_frame_cpu_ms: 0.0,
                last_scroll_top: None,
                scroll_direction_up: true,
                expected_typed_text: String::with_capacity(keystroke_cap),
                observed_typed_text: String::new(),
                keystroke_used_fallback: false,
                scroll_used_fallback: false,
                pending: None,
                keystroke_samples: Vec::with_capacity(keystroke_cap),
                discrete_scroll_samples: Vec::with_capacity(discrete_cap),
                continuous_prev_frame_at: None,
                continuous_prev_scroll_top: None,
                continuous_intervals_ms: Vec::with_capacity(cont_cap),
                continuous_cpu_ms: Vec::with_capacity(cont_cap),
                continuous_scroll_changes: 0,
                continuous_stalls_over_threshold: 0,
                continuous_estimated_dropped: 0,
                continuous_active_stalls: Vec::new(),
                display_refresh_interval_ms: None,
                display_refresh_hz: None,
                viewport_width_px: 0.0,
                viewport_height_px: 0.0,
                message_count: 0,
                on_complete: Some(on_complete),
            })),
        }
    }

    /// Returns `true` once all benchmark phases have finished and emitted their capture.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        self.shared.borrow().stage == ProbeStage::Completed
    }

    /// Records the start of [`ShaleRootView::render`] in the same monotonic clock domain.
    pub(crate) fn begin_render(&self, window: &Window, cx: &App, active_messages: usize) {
        let mut s = self.shared.borrow_mut();
        s.current_render_started_at = Some(Instant::now());
        s.message_count = active_messages;
        let vp = window.viewport_size();
        s.viewport_width_px = vp.width.into();
        s.viewport_height_px = vp.height.into();
        if s.display_refresh_interval_ms.is_none()
            && let Some(interval) = window.refresh_interval(cx)
        {
            let ms = interval.as_secs_f64() * 1_000.0;
            if ms.is_finite() && ms > 0.0 {
                s.display_refresh_interval_ms = Some(ms);
                s.display_refresh_hz = Some(1_000.0 / ms);
            }
        }
    }

    /// Returns a handle that records the laid-out thread viewport bounds during `prepaint`.
    pub(crate) fn record_thread_viewport_bounds(&self, bounds: Bounds<Pixels>) {
        self.shared.borrow_mut().thread_viewport_bounds = Some(bounds);
    }

    /// Clones the internal shared probe handle for a single frame's passive paint callback.
    pub(crate) fn clone_handle(&self) -> Self {
        Self {
            shared: Rc::clone(&self.shared),
        }
    }

    /// Invoked from the root passive probe `canvas` during GPUI's `paint` phase (immediately
    /// before GPUI calls `window.present()`), correlating visible composer / scroll changes
    /// with pending inputs in the exact same [`Instant`] clock domain.
    pub(crate) fn on_paint_commit(
        &self,
        weak_view: &WeakEntity<ShaleRootView>,
        composer_text: &str,
        scroll_top: ListOffset,
        window: &mut Window,
    ) {
        let paint_at = Instant::now();
        let needs_next_frame = {
            let mut s = self.shared.borrow_mut();
            let frame_cpu_ms = s.current_render_started_at.take().map_or(0.0, |t0| {
                paint_at.saturating_duration_since(t0).as_secs_f64() * 1_000.0
            });
            s.last_frame_cpu_ms = frame_cpu_ms;
            s.last_scroll_top = Some(scroll_top);

            let mut request_post_present = false;
            match s.pending.as_mut() {
                Some(PendingCorrelation::Keystroke {
                    expected_text,
                    paint_committed_at,
                    frame_cpu_ms: sample_cpu,
                    skipped_unrelated_frames,
                    ..
                }) if paint_committed_at.is_none() => {
                    if composer_text == expected_text.as_str() {
                        *paint_committed_at = Some(paint_at);
                        *sample_cpu = frame_cpu_ms;
                        request_post_present = true;
                    } else {
                        *skipped_unrelated_frames = skipped_unrelated_frames.saturating_add(1);
                    }
                }
                Some(PendingCorrelation::DiscreteScroll {
                    before_top,
                    after_top,
                    paint_committed_at,
                    frame_cpu_ms: sample_cpu,
                    skipped_unrelated_frames,
                    ..
                }) if paint_committed_at.is_none() => {
                    if scroll_top != *before_top {
                        *paint_committed_at = Some(paint_at);
                        *after_top = Some(scroll_top);
                        *sample_cpu = frame_cpu_ms;
                        request_post_present = true;
                    } else {
                        *skipped_unrelated_frames = skipped_unrelated_frames.saturating_add(1);
                    }
                }
                _ => {}
            }

            if request_post_present && !s.scheduled_frame {
                s.scheduled_frame = true;
                true
            } else {
                false
            }
        };

        if needs_next_frame {
            schedule_probe_next_frame(weak_view.clone(), window);
        }
    }

    /// Wakes the probe if it is waiting for the target dataset (`min_messages`) to finish loading.
    pub(crate) fn maybe_start_if_dataset_ready(
        &self,
        weak_view: &WeakEntity<ShaleRootView>,
        active_messages: usize,
        window: &mut Window,
    ) {
        let should_schedule = {
            let mut s = self.shared.borrow_mut();
            s.message_count = active_messages;
            if s.stage == ProbeStage::WaitingForDataset && active_messages >= s.config.min_messages
            {
                s.stage = ProbeStage::FocusComposer;
                if !s.scheduled_frame {
                    s.scheduled_frame = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        if should_schedule {
            schedule_probe_next_frame(weak_view.clone(), window);
        }
    }

    /// Advances the probe state machine on a GPUI `window.on_next_frame` compositor callback.
    ///
    /// Runs at the `&mut App` level (never holding a mutable borrow on [`ShaleRootView`]) so
    /// `window.dispatch_keystroke` and `window.dispatch_event` can re-entrantly deliver events
    /// and entity subscriptions to [`ShaleRootView`] identically to real OS input events.
    pub(crate) fn on_frame_callback(
        &self,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let callback_now = Instant::now();

        // Mark this frame callback as consumed before inspecting state.
        {
            let mut s = self.shared.borrow_mut();
            s.scheduled_frame = false;
            if s.stage == ProbeStage::Completed {
                return;
            }
        }

        // First: finalize any correlated paint that just finished `window.present()`.
        let pending_outcome = self.resolve_pending_after_present(callback_now, view, cx);
        match pending_outcome {
            PendingResolution::StillWaiting => {
                // Keep watching until correlation or max_wait_frames_per_input elapses.
                self.schedule_next_frame_if_needed(view.downgrade(), window);
                return;
            }
            PendingResolution::CompletedWithGap(gap_ms) => {
                self.schedule_after_discrete_gap(view.downgrade(), gap_ms, window, cx);
                return;
            }
            PendingResolution::CompletedReady | PendingResolution::NonePending => {}
        }

        self.advance_stage(callback_now, view, window, cx);
    }

    /// Resumes after a discrete inter-input delay timer fires (outside `on_next_frame` so
    /// discrete inputs sample realistic arbitrary phases across the display VSync cycle).
    pub(crate) fn on_discrete_gap_elapsed(
        &self,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        {
            let mut s = self.shared.borrow_mut();
            s.waiting_gap_timer = false;
            if s.stage == ProbeStage::Completed || s.pending.is_some() {
                return;
            }
        }
        self.advance_stage(Instant::now(), view, window, cx);
    }

    fn resolve_pending_after_present(
        &self,
        present_at: Instant,
        view: &gpui_kit::Entity<ShaleRootView>,
        cx: &App,
    ) -> PendingResolution {
        let mut s = self.shared.borrow_mut();
        let max_wait = s.config.max_wait_frames_per_input;
        let gap_ms = s.config.discrete_input_gap_ms;

        let Some(pending) = s.pending.take() else {
            return PendingResolution::NonePending;
        };

        let composer_input = view.read(cx).composer_input.clone();
        let scroller = view.read(cx).scroller.clone();

        match pending {
            PendingCorrelation::Keystroke {
                index,
                is_warmup,
                ch,
                expected_text,
                input_received_at,
                cpu_dispatch_ms,
                paint_committed_at,
                frame_cpu_ms,
                skipped_unrelated_frames,
                mut wait_frames,
            } => {
                if let Some(paint_at) = paint_committed_at {
                    if !is_warmup {
                        let sample = NativeLatencySample {
                            index,
                            cpu_dispatch_ms,
                            frame_cpu_ms,
                            input_to_paint_ms: paint_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0,
                            input_to_present_ms: present_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0,
                            skipped_unrelated_frames,
                            correlated: true,
                            detail: ch.to_string(),
                        };
                        s.keystroke_samples.push(sample);
                        s.observed_typed_text = composer_input.read(cx).value().to_string();
                    }
                    if gap_ms > 0 && !is_warmup {
                        PendingResolution::CompletedWithGap(gap_ms)
                    } else {
                        PendingResolution::CompletedReady
                    }
                } else {
                    wait_frames += 1;
                    if wait_frames < max_wait {
                        s.pending = Some(PendingCorrelation::Keystroke {
                            index,
                            is_warmup,
                            ch,
                            expected_text,
                            input_received_at,
                            cpu_dispatch_ms,
                            paint_committed_at: None,
                            frame_cpu_ms,
                            skipped_unrelated_frames,
                            wait_frames,
                        });
                        PendingResolution::StillWaiting
                    } else {
                        if !is_warmup {
                            let elapsed_ms = present_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0;
                            let last_cpu = s.last_frame_cpu_ms;
                            s.keystroke_samples.push(NativeLatencySample {
                                index,
                                cpu_dispatch_ms,
                                frame_cpu_ms: last_cpu,
                                input_to_paint_ms: elapsed_ms,
                                input_to_present_ms: elapsed_ms,
                                skipped_unrelated_frames,
                                correlated: false,
                                detail: format!("{ch} (uncorrelated timeout)"),
                            });
                            s.observed_typed_text = composer_input.read(cx).value().to_string();
                        }
                        PendingResolution::CompletedReady
                    }
                }
            }
            PendingCorrelation::DiscreteScroll {
                index,
                is_warmup,
                before_top,
                after_top,
                input_received_at,
                cpu_dispatch_ms,
                paint_committed_at,
                frame_cpu_ms,
                skipped_unrelated_frames,
                mut wait_frames,
            } => {
                if let Some(paint_at) = paint_committed_at {
                    if !is_warmup {
                        let resolved_after =
                            after_top.unwrap_or_else(|| scroller.read(cx).logical_scroll_top());
                        s.discrete_scroll_samples.push(NativeLatencySample {
                            index,
                            cpu_dispatch_ms,
                            frame_cpu_ms,
                            input_to_paint_ms: paint_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0,
                            input_to_present_ms: present_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0,
                            skipped_unrelated_frames,
                            correlated: true,
                            detail: format!("{}->{}", before_top.item_ix, resolved_after.item_ix),
                        });
                    }
                    if gap_ms > 0 && !is_warmup {
                        PendingResolution::CompletedWithGap(gap_ms)
                    } else {
                        PendingResolution::CompletedReady
                    }
                } else {
                    wait_frames += 1;
                    if wait_frames < max_wait {
                        s.pending = Some(PendingCorrelation::DiscreteScroll {
                            index,
                            is_warmup,
                            before_top,
                            after_top,
                            input_received_at,
                            cpu_dispatch_ms,
                            paint_committed_at: None,
                            frame_cpu_ms,
                            skipped_unrelated_frames,
                            wait_frames,
                        });
                        PendingResolution::StillWaiting
                    } else {
                        if !is_warmup {
                            let elapsed_ms = present_at
                                .saturating_duration_since(input_received_at)
                                .as_secs_f64()
                                * 1_000.0;
                            let current = scroller.read(cx).logical_scroll_top();
                            let last_cpu = s.last_frame_cpu_ms;
                            s.discrete_scroll_samples.push(NativeLatencySample {
                                index,
                                cpu_dispatch_ms,
                                frame_cpu_ms: last_cpu,
                                input_to_paint_ms: elapsed_ms,
                                input_to_present_ms: elapsed_ms,
                                skipped_unrelated_frames,
                                correlated: false,
                                detail: format!(
                                    "{}->{} (uncorrelated timeout)",
                                    before_top.item_ix, current.item_ix
                                ),
                            });
                        }
                        PendingResolution::CompletedReady
                    }
                }
            }
        }
    }

    fn advance_stage(
        &self,
        now: Instant,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let weak_view = view.downgrade();
        let stage = self.shared.borrow().stage;
        match stage {
            ProbeStage::WaitingForDataset => {
                let active_msgs = view.read(cx).state.active_message_count();
                if active_msgs >= self.shared.borrow().config.min_messages {
                    self.shared.borrow_mut().stage = ProbeStage::FocusComposer;
                    self.schedule_next_frame_if_needed(weak_view, window);
                }
            }
            ProbeStage::FocusComposer => {
                let composer_input = view.read(cx).composer_input.clone();
                composer_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                    input.focus(window, cx);
                });
                view.update(cx, |_, cx| cx.notify());
                let warmup = self.shared.borrow().config.keystroke_warmup;
                self.shared.borrow_mut().stage = if warmup > 0 {
                    ProbeStage::KeystrokeWarmup { next_idx: 0 }
                } else {
                    ProbeStage::ClearComposerAfterWarmup
                };
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::KeystrokeWarmup { next_idx } => {
                let warmup_total = self.shared.borrow().config.keystroke_warmup;
                if next_idx >= warmup_total {
                    self.shared.borrow_mut().stage = ProbeStage::ClearComposerAfterWarmup;
                    self.schedule_next_frame_if_needed(weak_view, window);
                    return;
                }
                let ch =
                    KEYSTROKE_WARMUP_ALPHABET[next_idx % KEYSTROKE_WARMUP_ALPHABET.len()] as char;
                self.dispatch_single_keystroke(next_idx, true, ch, view, window, cx);
                self.shared.borrow_mut().stage = ProbeStage::KeystrokeWarmup {
                    next_idx: next_idx + 1,
                };
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::ClearComposerAfterWarmup => {
                let composer_input = view.read(cx).composer_input.clone();
                composer_input.update(cx, |input, cx| {
                    input.set_value("", window, cx);
                    input.focus(window, cx);
                });
                view.update(cx, |_, cx| cx.notify());
                {
                    let mut s = self.shared.borrow_mut();
                    s.expected_typed_text.clear();
                    s.observed_typed_text.clear();
                    s.stage = ProbeStage::KeystrokeMeasured { next_idx: 0 };
                }
                let gap_ms = self.shared.borrow().config.discrete_input_gap_ms;
                if gap_ms > 0 {
                    self.schedule_after_discrete_gap(weak_view, gap_ms, window, cx);
                } else {
                    self.schedule_next_frame_if_needed(weak_view, window);
                }
            }
            ProbeStage::KeystrokeMeasured { next_idx } => {
                let total = self.shared.borrow().config.keystroke_samples;
                if next_idx >= total {
                    let scroll_warmup = self.shared.borrow().config.scroll_warmup_steps;
                    self.shared.borrow_mut().stage = if scroll_warmup > 0 {
                        ProbeStage::ScrollWarmup { next_idx: 0 }
                    } else {
                        ProbeStage::DiscreteScrollMeasured { next_idx: 0 }
                    };
                    self.schedule_next_frame_if_needed(weak_view, window);
                    return;
                }
                let ch = KEYSTROKE_ALPHABET[next_idx % KEYSTROKE_ALPHABET.len()] as char;
                self.dispatch_single_keystroke(next_idx, false, ch, view, window, cx);
                self.shared.borrow_mut().stage = ProbeStage::KeystrokeMeasured {
                    next_idx: next_idx + 1,
                };
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::ScrollWarmup { next_idx } => {
                let warmup_total = self.shared.borrow().config.scroll_warmup_steps;
                if next_idx >= warmup_total {
                    self.shared.borrow_mut().stage =
                        ProbeStage::DiscreteScrollMeasured { next_idx: 0 };
                    let gap_ms = self.shared.borrow().config.discrete_input_gap_ms;
                    if gap_ms > 0 {
                        self.schedule_after_discrete_gap(weak_view, gap_ms, window, cx);
                    } else {
                        self.schedule_next_frame_if_needed(weak_view, window);
                    }
                    return;
                }
                self.dispatch_one_page_scroll(next_idx, true, view, window, cx);
                self.shared.borrow_mut().stage = ProbeStage::ScrollWarmup {
                    next_idx: next_idx + 1,
                };
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::DiscreteScrollMeasured { next_idx } => {
                let total = self.shared.borrow().config.discrete_scroll_steps;
                if next_idx >= total {
                    self.shared.borrow_mut().stage = ProbeStage::PrepareContinuousScroll;
                    self.schedule_next_frame_if_needed(weak_view, window);
                    return;
                }
                self.dispatch_one_page_scroll(next_idx, false, view, window, cx);
                self.shared.borrow_mut().stage = ProbeStage::DiscreteScrollMeasured {
                    next_idx: next_idx + 1,
                };
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::PrepareContinuousScroll => {
                // Establish continuous-scroll baseline right before frame 0 so zero
                // pre-burst idle gaps are ever recorded in `frame_intervals_ms`.
                let current_top = view.read(cx).scroller.read(cx).logical_scroll_top();
                {
                    let mut s = self.shared.borrow_mut();
                    s.continuous_prev_frame_at = Some(now);
                    s.continuous_prev_scroll_top = Some(current_top);
                    s.stage = ProbeStage::ContinuousScroll {
                        frames_completed: 0,
                    };
                }
                self.dispatch_continuous_scroll_step(view, window, cx);
                self.schedule_next_frame_if_needed(weak_view, window);
            }
            ProbeStage::ContinuousScroll { frames_completed } => {
                let target_frames = self.shared.borrow().config.continuous_scroll_frames;
                let current_top = view.read(cx).scroller.read(cx).logical_scroll_top();

                let finished = {
                    let mut s = self.shared.borrow_mut();
                    let interval_ms = s.continuous_prev_frame_at.replace(now).map_or(0.0, |prev| {
                        now.saturating_duration_since(prev).as_secs_f64() * 1_000.0
                    });
                    let frame_cpu_ms = s.last_frame_cpu_ms;
                    let dropped_threshold =
                        dropped_frame_threshold_ms(s.display_refresh_interval_ms);

                    if s.continuous_prev_scroll_top != Some(current_top) {
                        s.continuous_scroll_changes += 1;
                    }
                    s.continuous_prev_scroll_top = Some(current_top);

                    s.continuous_intervals_ms.push(interval_ms);
                    s.continuous_cpu_ms.push(frame_cpu_ms);

                    if interval_ms > s.config.stall_threshold_ms {
                        s.continuous_stalls_over_threshold += 1;
                        if s.continuous_active_stalls.len() < MAX_RECORDED_ACTIVE_STALLS {
                            s.continuous_active_stalls.push(ActiveScrollStall {
                                frame_index: frames_completed,
                                interval_ms,
                                frame_cpu_ms,
                                scroll_top_item_ix: current_top.item_ix,
                            });
                        }
                    }
                    if interval_ms > dropped_threshold {
                        s.continuous_estimated_dropped += 1;
                    }

                    let next_completed = frames_completed + 1;
                    if next_completed >= target_frames {
                        s.stage = ProbeStage::Completed;
                        true
                    } else {
                        s.stage = ProbeStage::ContinuousScroll {
                            frames_completed: next_completed,
                        };
                        false
                    }
                };

                if finished {
                    self.emit_completion(view, cx);
                } else {
                    self.dispatch_continuous_scroll_step(view, window, cx);
                    self.schedule_next_frame_if_needed(weak_view, window);
                }
            }
            ProbeStage::Completed => {}
        }
    }

    fn dispatch_single_keystroke(
        &self,
        index: usize,
        is_warmup: bool,
        ch: char,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let composer_input = view.read(cx).composer_input.clone();
        let mut expected_text = composer_input.read(cx).value().to_string();
        expected_text.push(ch);

        let ch_str = ch.to_string();
        let keystroke = Keystroke {
            key: ch_str.clone(),
            key_char: Some(ch_str),
            ..Default::default()
        };

        let input_received_at = Instant::now();
        let dispatched = window.dispatch_keystroke(keystroke, cx);
        let mut used_fallback = false;
        if !dispatched || composer_input.read(cx).value().as_ref() != expected_text.as_str() {
            used_fallback = true;
            composer_input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.set_value(expected_text.clone(), window, cx);
            });
        }
        let cpu_dispatch_ms = input_received_at.elapsed().as_secs_f64() * 1_000.0;
        view.update(cx, |_, cx| cx.notify());

        let mut s = self.shared.borrow_mut();
        if used_fallback && !is_warmup {
            s.keystroke_used_fallback = true;
        }
        if !is_warmup {
            s.expected_typed_text.push(ch);
        }
        s.pending = Some(PendingCorrelation::Keystroke {
            index,
            is_warmup,
            ch,
            expected_text,
            input_received_at,
            cpu_dispatch_ms,
            paint_committed_at: None,
            frame_cpu_ms: 0.0,
            skipped_unrelated_frames: 0,
            wait_frames: 0,
        });
    }

    fn dispatch_one_page_scroll(
        &self,
        index: usize,
        is_warmup: bool,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let scroller = view.read(cx).scroller.clone();
        let item_count = scroller.read(cx).item_count();
        let before_top = scroller.read(cx).logical_scroll_top();

        let (scroll_pos, page_px, direction_up) = {
            let mut s = self.shared.borrow_mut();
            // Flip scroll direction cleanly before clamping against either end of the thread.
            if before_top.item_ix <= 20 {
                s.scroll_direction_up = false;
            } else if item_count > 20 && before_top.item_ix >= item_count.saturating_sub(20) {
                s.scroll_direction_up = true;
            }
            let (pos, page) = scroll_target_point_and_page(s.thread_viewport_bounds, window);
            (pos, page, s.scroll_direction_up)
        };

        let delta_y = if direction_up { page_px } else { -page_px };
        let input_received_at = Instant::now();
        let mut used_fallback = false;
        self.dispatch_scroll_pixels(
            scroll_pos,
            delta_y,
            item_count,
            before_top,
            direction_up,
            8,
            &scroller,
            window,
            cx,
            &mut used_fallback,
        );
        let cpu_dispatch_ms = input_received_at.elapsed().as_secs_f64() * 1_000.0;
        view.update(cx, |_, cx| cx.notify());

        let mut s = self.shared.borrow_mut();
        if used_fallback && !is_warmup {
            s.scroll_used_fallback = true;
        }
        s.pending = Some(PendingCorrelation::DiscreteScroll {
            index,
            is_warmup,
            before_top,
            after_top: None,
            input_received_at,
            cpu_dispatch_ms,
            paint_committed_at: None,
            frame_cpu_ms: 0.0,
            skipped_unrelated_frames: 0,
            wait_frames: 0,
        });
    }

    fn dispatch_continuous_scroll_step(
        &self,
        view: &gpui_kit::Entity<ShaleRootView>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let scroller = view.read(cx).scroller.clone();
        let item_count = scroller.read(cx).item_count();
        let before_top = scroller.read(cx).logical_scroll_top();

        let (scroll_pos, step_px, direction_up) = {
            let mut s = self.shared.borrow_mut();
            if before_top.item_ix <= 20 {
                s.scroll_direction_up = false;
            } else if item_count > 20 && before_top.item_ix >= item_count.saturating_sub(20) {
                s.scroll_direction_up = true;
            }
            let (pos, _) = scroll_target_point_and_page(s.thread_viewport_bounds, window);
            (
                pos,
                s.config.continuous_scroll_px_per_frame,
                s.scroll_direction_up,
            )
        };

        let delta_y = if direction_up { step_px } else { -step_px };
        let mut used_fallback = false;
        self.dispatch_scroll_pixels(
            scroll_pos,
            delta_y,
            item_count,
            before_top,
            direction_up,
            2,
            &scroller,
            window,
            cx,
            &mut used_fallback,
        );
        if used_fallback {
            self.shared.borrow_mut().scroll_used_fallback = true;
        }
        view.update(cx, |_, cx| cx.notify());
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_scroll_pixels(
        &self,
        position: gpui_kit::Point<Pixels>,
        delta_y: f32,
        item_count: usize,
        before_top: ListOffset,
        direction_up: bool,
        fallback_item_step: usize,
        scroller: &gpui_kit::Entity<gpui_kit::component::message_scroller::MessageScrollerState>,
        window: &mut Window,
        cx: &mut App,
        used_fallback: &mut bool,
    ) {
        let event = PlatformInput::Scroll(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(delta_y))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::Pointer,
        });
        let _ = window.dispatch_event(event, cx);

        if scroller.read(cx).logical_scroll_top() == before_top && item_count > 1 {
            // Try the opposite wheel sign once in case the viewport was clamped at an edge.
            let flip_event = PlatformInput::Scroll(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(-delta_y))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
                source: ScrollSource::Pointer,
            });
            let _ = window.dispatch_event(flip_event, cx);

            if scroller.read(cx).logical_scroll_top() != before_top {
                let mut s = self.shared.borrow_mut();
                s.scroll_direction_up = !s.scroll_direction_up;
                return;
            }

            // Fallback to programmatic `scroll_to_item` if hit-testing missed (e.g. minimized).
            *used_fallback = true;
            let max_ix = item_count.saturating_sub(1);
            let current_ix = before_top.item_ix.min(max_ix);
            let target_ix = if direction_up {
                current_ix
                    .checked_sub(fallback_item_step)
                    .unwrap_or_else(|| (current_ix + fallback_item_step).min(max_ix))
            } else {
                let down = (current_ix + fallback_item_step).min(max_ix);
                if down == current_ix {
                    current_ix.saturating_sub(fallback_item_step)
                } else {
                    down
                }
            };
            scroller.update(cx, |scroller, cx| {
                let _ = scroller.scroll_to_item(target_ix, cx);
            });
        }
    }

    fn schedule_next_frame_if_needed(
        &self,
        weak_view: WeakEntity<ShaleRootView>,
        window: &mut Window,
    ) {
        let should_schedule = {
            let mut s = self.shared.borrow_mut();
            if s.scheduled_frame || s.stage == ProbeStage::Completed {
                false
            } else {
                s.scheduled_frame = true;
                true
            }
        };
        if should_schedule {
            schedule_probe_next_frame(weak_view, window);
        }
    }

    fn schedule_after_discrete_gap(
        &self,
        weak_view: WeakEntity<ShaleRootView>,
        gap_ms: u64,
        window: &mut Window,
        cx: &mut App,
    ) {
        {
            let mut s = self.shared.borrow_mut();
            if s.waiting_gap_timer || s.stage == ProbeStage::Completed {
                return;
            }
            s.waiting_gap_timer = true;
        }
        window
            .spawn(cx, async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(gap_ms))
                    .await;
                let _ = cx.update(|window, app| {
                    step_latency_probe_after_gap_on_app(&weak_view, window, app);
                });
            })
            .detach();
    }

    fn emit_completion(&self, view: &gpui_kit::Entity<ShaleRootView>, cx: &App) {
        let (capture, callback) = {
            let mut s = self.shared.borrow_mut();
            let cb = s.on_complete.take();
            let root = view.read(cx);
            let observed = if s.observed_typed_text.is_empty() {
                root.composer_input.read(cx).value().to_string()
            } else {
                s.observed_typed_text.clone()
            };
            let characters_in_order = observed == s.expected_typed_text;
            let dropped_threshold = dropped_frame_threshold_ms(s.display_refresh_interval_ms);

            let capture = NativeLatencyCapture {
                schema_version: NATIVE_LATENCY_SCHEMA_VERSION,
                clock_domain: "std::time::Instant".to_owned(),
                present_boundary_method: "gpui_paint_commit_and_post_present_next_frame".to_owned(),
                platform: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
                build_profile: if cfg!(debug_assertions) {
                    "debug".to_owned()
                } else {
                    "release".to_owned()
                },
                message_count: root.state.active_message_count(),
                viewport_width_px: s.viewport_width_px,
                viewport_height_px: s.viewport_height_px,
                display_refresh_interval_ms: s.display_refresh_interval_ms,
                display_refresh_hz: s.display_refresh_hz,
                keystroke_dispatch_mode: if s.keystroke_used_fallback {
                    "composer_state_fallback".to_owned()
                } else {
                    "window_dispatch_keystroke".to_owned()
                },
                scroll_dispatch_mode: if s.scroll_used_fallback {
                    "scroller_state_fallback".to_owned()
                } else {
                    "window_scroll_event".to_owned()
                },
                config: s.config.clone(),
                expected_typed_text: s.expected_typed_text.clone(),
                observed_typed_text: observed,
                characters_in_order,
                keystroke_samples: s.keystroke_samples.clone(),
                discrete_scroll_samples: s.discrete_scroll_samples.clone(),
                continuous_scroll: ContinuousScrollCapture {
                    frames_driven: s.continuous_intervals_ms.len(),
                    frame_intervals_ms: s.continuous_intervals_ms.clone(),
                    frame_cpu_ms: s.continuous_cpu_ms.clone(),
                    stall_threshold_ms: s.config.stall_threshold_ms,
                    dropped_frame_threshold_ms: dropped_threshold,
                    stalls_over_threshold: s.continuous_stalls_over_threshold,
                    estimated_dropped_frames: s.continuous_estimated_dropped,
                    scroll_position_changes: s.continuous_scroll_changes,
                    active_stalls: s.continuous_active_stalls.clone(),
                },
            };
            (capture, cb)
        };

        if let Some(cb) = callback {
            (cb)(capture);
        }
    }
}

enum PendingResolution {
    NonePending,
    StillWaiting,
    CompletedReady,
    CompletedWithGap(u64),
}

fn step_latency_probe_frame_on_app(
    weak_view: &WeakEntity<ShaleRootView>,
    window: &mut Window,
    app: &mut App,
) {
    let Some(view) = weak_view.upgrade() else {
        return;
    };
    let probe = view
        .read(app)
        .latency_probe
        .as_ref()
        .map(NativeLatencyProbe::clone_handle);
    if let Some(probe) = probe {
        probe.on_frame_callback(&view, window, app);
    }
}

fn step_latency_probe_after_gap_on_app(
    weak_view: &WeakEntity<ShaleRootView>,
    window: &mut Window,
    app: &mut App,
) {
    let Some(view) = weak_view.upgrade() else {
        return;
    };
    let probe = view
        .read(app)
        .latency_probe
        .as_ref()
        .map(NativeLatencyProbe::clone_handle);
    if let Some(probe) = probe {
        probe.on_discrete_gap_elapsed(&view, window, app);
    }
}

fn schedule_probe_next_frame(weak_view: WeakEntity<ShaleRootView>, window: &mut Window) {
    window.on_next_frame(move |window, app| {
        step_latency_probe_frame_on_app(&weak_view, window, app);
    });
}

fn scroll_target_point_and_page(
    thread_bounds: Option<Bounds<Pixels>>,
    window: &Window,
) -> (gpui_kit::Point<Pixels>, f32) {
    if let Some(bounds) = thread_bounds {
        let h: f32 = bounds.size.height.into();
        let w: f32 = bounds.size.width.into();
        if w > 1.0 && h > 1.0 {
            let page_px = (h * 0.85).max(240.0);
            return (bounds.center(), page_px);
        }
    }
    let vp = window.viewport_size();
    let w: f32 = vp.width.into();
    let h: f32 = vp.height.into();
    let page_px = (h * 0.65).max(240.0);
    (point(px(w * 0.5), px(h * 0.45)), page_px)
}

/// Computes the dropped-frame threshold in ms (`1.5 * display_refresh_interval_ms`, or
/// `12.5 ms` corresponding to 120 Hz when the display refresh interval is unavailable).
#[must_use]
pub fn dropped_frame_threshold_ms(display_refresh_interval_ms: Option<f64>) -> f64 {
    match display_refresh_interval_ms {
        Some(ms) if ms.is_finite() && ms > 0.0 => ms * 1.5,
        _ => 12.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_issue_362_workloads() {
        let cfg = NativeLatencyBenchConfig::default();
        assert_eq!(cfg.keystroke_samples, 20);
        assert_eq!(cfg.discrete_scroll_steps, 30);
        assert_eq!(cfg.continuous_scroll_frames, 120);
        assert!((cfg.stall_threshold_ms - 12.0).abs() < 1e-9);
    }

    #[test]
    fn sanitized_config_clamps_invalid_bounds() {
        let cfg = NativeLatencyBenchConfig {
            keystroke_samples: 0,
            discrete_scroll_steps: 0,
            continuous_scroll_frames: 0,
            continuous_scroll_px_per_frame: -5.0,
            stall_threshold_ms: f64::NAN,
            max_wait_frames_per_input: 0,
            ..NativeLatencyBenchConfig::default()
        }
        .sanitized();

        assert_eq!(cfg.keystroke_samples, 1);
        assert_eq!(cfg.discrete_scroll_steps, 1);
        assert_eq!(cfg.continuous_scroll_frames, 2);
        assert_eq!(
            cfg.continuous_scroll_px_per_frame,
            DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME
        );
        assert_eq!(cfg.stall_threshold_ms, DEFAULT_STALL_THRESHOLD_MS);
        assert_eq!(cfg.max_wait_frames_per_input, 4);
    }

    #[test]
    fn dropped_frame_threshold_uses_display_refresh_or_120hz_fallback() {
        assert!((dropped_frame_threshold_ms(Some(8.3333)) - 12.49995).abs() < 1e-4);
        assert!((dropped_frame_threshold_ms(Some(16.6667)) - 25.00005).abs() < 1e-4);
        assert!((dropped_frame_threshold_ms(None) - 12.5).abs() < 1e-9);
        assert!((dropped_frame_threshold_ms(Some(0.0)) - 12.5).abs() < 1e-9);
    }

    #[test]
    fn capture_round_trips_through_serde_json() {
        let capture = NativeLatencyCapture {
            schema_version: NATIVE_LATENCY_SCHEMA_VERSION,
            clock_domain: "std::time::Instant".to_owned(),
            present_boundary_method: "gpui_paint_commit_and_post_present_next_frame".to_owned(),
            platform: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            build_profile: "release".to_owned(),
            message_count: 10_000,
            viewport_width_px: 1440.0,
            viewport_height_px: 900.0,
            display_refresh_interval_ms: Some(8.333),
            display_refresh_hz: Some(120.0),
            keystroke_dispatch_mode: "window_dispatch_keystroke".to_owned(),
            scroll_dispatch_mode: "window_scroll_event".to_owned(),
            config: NativeLatencyBenchConfig::default(),
            expected_typed_text: "shale".to_owned(),
            observed_typed_text: "shale".to_owned(),
            characters_in_order: true,
            keystroke_samples: vec![NativeLatencySample {
                index: 0,
                cpu_dispatch_ms: 0.12,
                frame_cpu_ms: 0.85,
                input_to_paint_ms: 1.9,
                input_to_present_ms: 8.4,
                skipped_unrelated_frames: 0,
                correlated: true,
                detail: "s".to_owned(),
            }],
            discrete_scroll_samples: vec![NativeLatencySample {
                index: 0,
                cpu_dispatch_ms: 0.18,
                frame_cpu_ms: 1.4,
                input_to_paint_ms: 2.5,
                input_to_present_ms: 9.1,
                skipped_unrelated_frames: 1,
                correlated: true,
                detail: "9980->9965".to_owned(),
            }],
            continuous_scroll: ContinuousScrollCapture {
                frames_driven: 2,
                frame_intervals_ms: vec![8.3, 14.2],
                frame_cpu_ms: vec![1.1, 2.3],
                stall_threshold_ms: 12.0,
                dropped_frame_threshold_ms: 12.5,
                stalls_over_threshold: 1,
                estimated_dropped_frames: 1,
                scroll_position_changes: 2,
                active_stalls: vec![ActiveScrollStall {
                    frame_index: 1,
                    interval_ms: 14.2,
                    frame_cpu_ms: 2.3,
                    scroll_top_item_ix: 9950,
                }],
            },
        };

        let encoded = serde_json::to_string(&capture).expect("serialize capture");
        let decoded: NativeLatencyCapture =
            serde_json::from_str(&encoded).expect("deserialize capture");
        assert_eq!(decoded, capture);
    }

    #[gpui_kit::test]
    fn normal_root_view_has_no_latency_probe_attached(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        use gpui_kit::base::Root;
        use gpui_kit::test::TestWindowExt as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let cb: crate::CommandCallback = Arc::new(|_| {});
        let mut view_slot = None;
        let handle = cx.open_window(gpui_kit::size(px(1440.), px(900.)), |window, cx| {
            let view = cx
                .new(|cx| ShaleRootView::with_state(crate::demo_showcase_state(), cb, window, cx));
            view_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = view_slot.expect("root view created");
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(!view.read(cx).has_native_latency_probe());
            assert!(!view.read(cx).is_native_latency_probe_completed());
        })
        .expect("render normal view");
    }

    #[gpui_kit::test]
    fn native_latency_probe_correlates_keystrokes_and_10k_scrolls_end_to_end(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Mutex;

        use gpui_kit::AppContext as _;
        use gpui_kit::base::Root;
        use gpui_kit::test::TestWindowExt as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let cb: crate::CommandCallback = Arc::new(|_| {});
        let mut view_slot = None;
        let handle = cx.open_window(gpui_kit::size(px(1440.), px(900.)), |window, cx| {
            let view = cx
                .new(|cx| ShaleRootView::with_state(crate::benchmark_10k_state(), cb, window, cx));
            view_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = view_slot.expect("10k root view created");

        let captured: Arc<Mutex<Option<NativeLatencyCapture>>> = Arc::new(Mutex::new(None));
        let captured_writer = Arc::clone(&captured);

        let cfg = NativeLatencyBenchConfig {
            keystroke_samples: 8,
            keystroke_warmup: 2,
            discrete_scroll_steps: 10,
            scroll_warmup_steps: 2,
            continuous_scroll_frames: 20,
            continuous_scroll_px_per_frame: 64.0,
            min_messages: 10_000,
            discrete_input_gap_ms: 0,
            stall_threshold_ms: 12.0,
            max_wait_frames_per_input: 16,
        };

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, cx| {
                v.attach_native_latency_probe(
                    cfg.clone(),
                    Arc::new(move |report| {
                        *captured_writer.lock().expect("capture lock") = Some(report);
                    }),
                    window,
                    cx,
                );
            });
            assert!(view.read(cx).has_native_latency_probe());

            // Drive GPUI frames (`simulate_next_frame` -> `render_frame`) just like the native loop.
            for _ in 0..250 {
                let ran = window.simulate_next_frame(cx);
                window.render_frame(cx);
                if view.read(cx).is_native_latency_probe_completed() {
                    break;
                }
                if ran == 0 {
                    // One extra render in case a paint callback scheduled the next frame.
                    window.render_frame(cx);
                }
            }
            assert!(
                view.read(cx).is_native_latency_probe_completed(),
                "native latency probe should complete within bounded frames"
            );
        })
        .expect("run probe in headless GPUI window");

        let report = captured
            .lock()
            .expect("capture lock")
            .clone()
            .expect("capture emitted on completion");

        assert_eq!(report.schema_version, NATIVE_LATENCY_SCHEMA_VERSION);
        assert_eq!(report.clock_domain, "std::time::Instant");
        assert_eq!(report.message_count, 10_000);
        assert_eq!(report.keystroke_dispatch_mode, "window_dispatch_keystroke");
        assert_eq!(report.scroll_dispatch_mode, "window_scroll_event");
        assert!(
            report.characters_in_order,
            "typed characters must stay in order"
        );
        assert_eq!(report.expected_typed_text.len(), 8);
        assert_eq!(report.observed_typed_text, report.expected_typed_text);
        assert_eq!(report.keystroke_samples.len(), 8);
        assert!(
            report.keystroke_samples.iter().all(|s| s.correlated),
            "every keystroke sample must correlate with its first painted frame: {:?}",
            report.keystroke_samples
        );
        assert!(
            report
                .keystroke_samples
                .iter()
                .all(|s| s.input_to_present_ms >= s.input_to_paint_ms
                    && s.input_to_paint_ms >= s.cpu_dispatch_ms)
        );

        assert_eq!(report.discrete_scroll_samples.len(), 10);
        assert!(
            report.discrete_scroll_samples.iter().all(|s| s.correlated),
            "every discrete one-page scroll must correlate with its visible scroll change: {:?}",
            report.discrete_scroll_samples
        );

        assert_eq!(report.continuous_scroll.frames_driven, 20);
        assert_eq!(report.continuous_scroll.frame_intervals_ms.len(), 20);
        assert_eq!(report.continuous_scroll.frame_cpu_ms.len(), 20);
        assert!(
            report.continuous_scroll.scroll_position_changes >= 10,
            "continuous scroll must visibly advance across the 10k thread (changes={})",
            report.continuous_scroll.scroll_position_changes
        );
    }

    #[gpui_kit::test]
    fn native_latency_probe_waits_for_async_conversation_loaded_before_starting(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::sync::Mutex;

        use gpui_kit::AppContext as _;
        use gpui_kit::base::Root;
        use gpui_kit::test::TestWindowExt as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let cb: crate::CommandCallback = Arc::new(|_| {});
        let mut view_slot = None;
        let handle = cx.open_window(gpui_kit::size(px(1440.), px(900.)), |window, cx| {
            let mut initial = crate::ShaleUiState::default();
            initial.accept_initial_conversation = true;
            let view = cx.new(|cx| ShaleRootView::with_state(initial, cb, window, cx));
            view_slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = view_slot.expect("empty root view created");

        let captured: Arc<Mutex<Option<NativeLatencyCapture>>> = Arc::new(Mutex::new(None));
        let captured_writer = Arc::clone(&captured);

        let demo_state = crate::demo_showcase_state();
        let expected_msgs = demo_state.active_message_count();
        let demo_tree = demo_state.active_tree.expect("demo showcase active tree");

        let cfg = NativeLatencyBenchConfig {
            keystroke_samples: 3,
            keystroke_warmup: 1,
            discrete_scroll_steps: 2,
            scroll_warmup_steps: 1,
            continuous_scroll_frames: 4,
            continuous_scroll_px_per_frame: 32.0,
            min_messages: expected_msgs,
            discrete_input_gap_ms: 0,
            stall_threshold_ms: 12.0,
            max_wait_frames_per_input: 12,
        };

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, cx| {
                v.attach_native_latency_probe(
                    cfg,
                    Arc::new(move |report| {
                        *captured_writer.lock().expect("capture lock") = Some(report);
                    }),
                    window,
                    cx,
                );
            });
            // While empty, probe stays parked in WaitingForDataset (no premature completion).
            assert_eq!(window.simulate_next_frame(cx), 0);
            assert!(!view.read(cx).is_native_latency_probe_completed());

            // Deliver ConversationLoaded just like ShaleEngine bootstrap does.
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    shale_core::CoreEvent::ConversationLoaded {
                        tree: Box::new(demo_tree),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);

            for _ in 0..80 {
                let _ = window.simulate_next_frame(cx);
                window.render_frame(cx);
                if view.read(cx).is_native_latency_probe_completed() {
                    break;
                }
            }
            assert!(view.read(cx).is_native_latency_probe_completed());
        })
        .expect("async load wake test");

        let report = captured
            .lock()
            .expect("capture lock")
            .clone()
            .expect("capture emitted after async ConversationLoaded");
        assert_eq!(report.message_count, expected_msgs);
        assert_eq!(report.keystroke_samples.len(), 3);
        assert!(report.characters_in_order);
        assert_eq!(report.discrete_scroll_samples.len(), 2);
        assert_eq!(report.continuous_scroll.frames_driven, 4);
    }
}
