//! Frame timing and the numbers of the performance chip.

/// Rolling window size for frame-interval averaging and p95 calculation.
const FRAME_TIMING_WINDOW: usize = 60;
/// Ignore inter-frame gaps longer than 2 seconds (e.g. window suspended,
/// minimized, or idle before sampling resumed) so stale pauses do not skew
/// the rolling FPS readout.
const MAX_FRAME_INTERVAL_MS: f32 = 2_000.0;
/// Minimum positive frame interval (0.1 ms = 10,000 fps) to guard against
/// zero-duration clock ticks on coarse timers.
const MIN_FRAME_INTERVAL_MS: f32 = 0.1;

/// Live client telemetry displayed in the title bar performance chip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerfMetrics {
    /// Resident process memory in MiB (`0.0` before the first RSS sample).
    pub rss_mb: f32,
    /// Measured frames per second from the rolling frame-interval window, or
    /// `None` before any frame intervals have been measured.
    pub fps: Option<f32>,
    /// Rolling average frame interval in milliseconds, or `None` before samples exist.
    pub frame_time_ms: Option<f32>,
    /// Rolling 95th-percentile frame interval in milliseconds, or `None` before samples exist.
    pub p95_frame_ms: Option<f32>,
}

impl Default for PerfMetrics {
    fn default() -> Self {
        Self {
            rss_mb: 0.0,
            fps: None,
            frame_time_ms: None,
            p95_frame_ms: None,
        }
    }
}

impl PerfMetrics {
    /// Formats the resident memory readout, or `"-- MB"` when no positive sample exists.
    #[must_use]
    pub fn rss_label(&self) -> String {
        if self.rss_mb.is_finite() && self.rss_mb > 0.0 {
            format!("{:.0} MB", self.rss_mb)
        } else {
            "-- MB".to_owned()
        }
    }

    /// Formats the measured FPS readout, or `"--"` before frame samples exist.
    #[must_use]
    pub fn fps_label(&self) -> String {
        match self.fps {
            Some(fps) if fps.is_finite() && fps > 0.0 => format!("{fps:.0} fps"),
            _ => "--".to_owned(),
        }
    }

    /// Formats a descriptive accessibility summary including avg/p95 frame time when measured.
    #[must_use]
    pub fn summary_label(&self) -> String {
        let rss = self.rss_label();
        let fps = self.fps_label();
        match (self.frame_time_ms, self.p95_frame_ms) {
            (Some(avg), Some(p95)) if avg.is_finite() && p95.is_finite() => {
                format!("Performance: {rss} · {fps} (avg {avg:.1} ms, p95 {p95:.1} ms)")
            }
            _ => format!("Performance: {rss} · {fps}"),
        }
    }
}

/// Fixed-capacity rolling frame-interval sampler that computes average FPS,
/// mean frame time, and p95 frame time without per-frame heap allocations.
#[derive(Debug, Clone)]
pub struct FrameTimingTracker {
    samples_ms: [f32; FRAME_TIMING_WINDOW],
    len: usize,
    cursor: usize,
    last_frame_at: Option<std::time::Instant>,
    last_published_at: Option<std::time::Instant>,
}

impl Default for FrameTimingTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTimingTracker {
    /// Creates an empty tracker with no frame samples.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            samples_ms: [0.0; FRAME_TIMING_WINDOW],
            len: 0,
            cursor: 0,
            last_frame_at: None,
            last_published_at: None,
        }
    }

    /// Forgets the previous frame but keeps the samples, so that the time without frames
    /// that follows is not measured as one slow frame.
    pub fn pause(&mut self) {
        self.last_frame_at = None;
    }

    /// Clears all buffered frame samples and resets timing state.
    pub fn reset(&mut self) {
        self.len = 0;
        self.cursor = 0;
        self.last_frame_at = None;
        self.last_published_at = None;
    }

    /// Number of valid frame-interval samples currently in the rolling window.
    #[must_use]
    pub const fn sample_count(&self) -> usize {
        self.len
    }

    /// Records a single inter-frame duration. Returns `true` if the interval was
    /// within the valid measurement range and stored in the rolling window.
    pub fn record_interval(&mut self, interval: std::time::Duration) -> bool {
        let ms = interval.as_secs_f32() * 1000.0;
        if !ms.is_finite() || !(MIN_FRAME_INTERVAL_MS..=MAX_FRAME_INTERVAL_MS).contains(&ms) {
            return false;
        }
        self.samples_ms[self.cursor] = ms;
        self.cursor = (self.cursor + 1) % FRAME_TIMING_WINDOW;
        if self.len < FRAME_TIMING_WINDOW {
            self.len += 1;
        }
        true
    }

    /// Records a frame timestamp. The first timestamp establishes the baseline;
    /// subsequent timestamps record their delta since the previous frame.
    pub fn record_frame_at(&mut self, now: std::time::Instant) -> bool {
        if let Some(prev) = self.last_frame_at {
            let dt = now.saturating_duration_since(prev);
            self.last_frame_at = Some(now);
            self.record_interval(dt)
        } else {
            self.last_frame_at = Some(now);
            false
        }
    }

    /// Returns `(fps, avg_frame_ms, p95_frame_ms)` across the rolling window, or
    /// `(None, None, None)` before any valid interval has been recorded.
    #[must_use]
    pub fn snapshot(&self) -> (Option<f32>, Option<f32>, Option<f32>) {
        if self.len == 0 {
            return (None, None, None);
        }
        let slice = &self.samples_ms[..self.len];
        let sum: f32 = slice.iter().copied().sum();
        let avg_ms = sum / self.len as f32;
        if !avg_ms.is_finite() || avg_ms <= 0.0 {
            return (None, None, None);
        }
        let fps = 1000.0 / avg_ms;

        let mut sorted = [0.0f32; FRAME_TIMING_WINDOW];
        sorted[..self.len].copy_from_slice(slice);
        sorted[..self.len].sort_by(f32::total_cmp);
        let p95_idx = (self.len * 95)
            .div_ceil(100)
            .saturating_sub(1)
            .min(self.len - 1);
        let p95_ms = sorted[p95_idx];

        (Some(fps), Some(avg_ms), Some(p95_ms))
    }

    /// Returns `true` when at least `min_interval` has elapsed since the previous
    /// UI publish (or immediately for the very first sample).
    pub fn should_publish(
        &mut self,
        now: std::time::Instant,
        min_interval: std::time::Duration,
    ) -> bool {
        match self.last_published_at {
            Some(prev) if now.saturating_duration_since(prev) < min_interval => false,
            _ => {
                self.last_published_at = Some(now);
                true
            }
        }
    }
}
