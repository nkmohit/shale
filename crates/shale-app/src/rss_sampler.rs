//! Demand-driven RSS sampling for the titlebar performance chip.
//!
//! The sampler runs off the UI thread and only while a focused, visible window shows the
//! chip. Otherwise it waits on its control channel with no timer armed, so an idle Shale
//! has no periodic wakeups.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Minimum MiB delta required to publish a background RSS update and repaint the UI.
const RSS_CHANGE_THRESHOLD_MIB: f32 = 0.1;

/// Converts a raw byte count into MiB (`0.0` when `bytes == 0`).
#[must_use]
pub fn rss_bytes_to_mib(bytes: u64) -> f32 {
    if bytes == 0 {
        return 0.0;
    }
    (bytes as f64 / (1024.0 * 1024.0)) as f32
}

/// Returns `true` when `next_mib` is positive, finite, and differs from `prev_mib`
/// by at least [`RSS_CHANGE_THRESHOLD_MIB`].
fn rss_mib_changed(prev_mib: f32, next_mib: f32) -> bool {
    next_mib.is_finite()
        && next_mib > 0.0
        && (prev_mib - next_mib).abs() >= RSS_CHANGE_THRESHOLD_MIB
}

/// Monotonically sequenced RSS reading published from the engine sampler to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RssSnapshot {
    /// Resident set size in bytes (`0` if unavailable).
    pub bytes: u64,
    /// Monotonic publication sequence number.
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RssControlState {
    active: bool,
    refresh_gen: u64,
}

/// Thread-safe handle used by the UI coordinator to pause, resume, or trigger an
/// immediate on-demand RSS sample in [`run_rss_sampler`].
#[derive(Debug, Clone)]
pub struct RssTelemetryControl {
    tx: watch::Sender<RssControlState>,
}

impl RssTelemetryControl {
    /// Marks live RSS telemetry as active and requests an immediate off-thread sample.
    pub fn activate_and_refresh(&self) {
        self.tx.send_modify(|state| {
            state.active = true;
            state.refresh_gen = state.refresh_gen.wrapping_add(1);
        });
    }

    /// Enables (with immediate refresh) or pauses background RSS sampling.
    ///
    /// Pausing when already paused is a no-op and does not wake the sampler task.
    pub fn set_active(&self, active: bool) {
        if active {
            self.activate_and_refresh();
        } else {
            self.tx.send_if_modified(|state| {
                if !state.active {
                    return false;
                }
                state.active = false;
                true
            });
        }
    }

    /// Returns whether live RSS polling is currently active.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.tx.borrow().active
    }

    /// Returns the monotonic on-demand refresh generation counter.
    #[must_use]
    pub fn refresh_gen(&self) -> u64 {
        self.tx.borrow().refresh_gen
    }
}

/// Receiver side of [`RssTelemetryControl`] consumed by [`run_rss_sampler`].
#[derive(Debug)]
pub struct RssControlReceiver {
    rx: watch::Receiver<RssControlState>,
}

/// Creates a paused-by-default control channel and snapshot broadcast sender for
/// RSS telemetry.
#[must_use]
pub fn rss_telemetry_channel(
    initial_bytes: u64,
) -> (
    RssTelemetryControl,
    RssControlReceiver,
    watch::Sender<RssSnapshot>,
) {
    let (control_tx, control_rx) = watch::channel(RssControlState::default());
    let (update_tx, _update_rx) = watch::channel(RssSnapshot {
        bytes: initial_bytes,
        seq: 0,
    });
    (
        RssTelemetryControl { tx: control_tx },
        RssControlReceiver { rx: control_rx },
        update_tx,
    )
}

/// Coordinates live-RSS demand across any number of open GPUI windows so the
/// engine sampler only runs while at least one focused, visible window displays
/// the live performance chip.
#[derive(Debug)]
pub struct RssDemandTracker {
    next_slot: u64,
    slots: HashMap<u64, bool>,
    control: RssTelemetryControl,
}

impl RssDemandTracker {
    /// Creates a new tracker wired to `control` (starts with zero active demand).
    #[must_use]
    pub fn new(control: RssTelemetryControl) -> Self {
        Self {
            next_slot: 1,
            slots: HashMap::new(),
            control,
        }
    }

    /// Reserves a unique window slot initialized as not displaying live RSS.
    pub fn allocate_slot(&mut self) -> u64 {
        let slot = self.next_slot;
        self.next_slot = self.next_slot.wrapping_add(1).max(1);
        self.slots.insert(slot, false);
        slot
    }

    /// Updates whether `slot` currently has a focused, visible live-RSS indicator.
    ///
    /// Transitioning `false -> true` activates polling and triggers an immediate
    /// on-demand refresh; when the last visible slot becomes `false`, polling
    /// pauses completely.
    pub fn set_slot_visible(&mut self, slot: u64, visible: bool) {
        let prev = self.slots.insert(slot, visible).unwrap_or(false);
        if visible {
            if !prev {
                self.control.activate_and_refresh();
            }
        } else if self.visible_count() == 0 {
            self.control.set_active(false);
        }
    }

    /// Removes a closed window slot and pauses polling if no visible slots remain.
    pub fn remove_slot(&mut self, slot: u64) {
        self.slots.remove(&slot);
        if self.visible_count() == 0 {
            self.control.set_active(false);
        }
    }

    /// Requests an immediate RSS refresh if at least one slot is currently visible.
    pub fn trigger_refresh_if_active(&self) {
        if self.visible_count() > 0 {
            self.control.activate_and_refresh();
        }
    }

    /// Returns the number of currently visible live-RSS window slots.
    #[must_use]
    pub fn visible_count(&self) -> usize {
        self.slots.values().filter(|&&visible| visible).count()
    }

    /// Returns whether `slot` is currently marked visible.
    #[must_use]
    pub fn is_slot_visible(&self, slot: u64) -> bool {
        self.slots.get(&slot).copied().unwrap_or(false)
    }

    /// Returns a reference to the underlying [`RssTelemetryControl`].
    #[must_use]
    pub fn control(&self) -> &RssTelemetryControl {
        &self.control
    }
}

/// Off-thread RSS sampler loop.
///
/// - While inactive (the default), it waits for a control change with no timer armed.
/// - On activation or an explicit refresh, it samples at once and publishes the reading even
///   if it did not change. If that sample fails, the refresh stays open until one succeeds.
/// - While active, it samples every `interval` and publishes a reading that moved by at
///   least [`RSS_CHANGE_THRESHOLD_MIB`]. The interval is fixed, so a jump in memory use
///   is never shown later than one interval.
pub async fn run_rss_sampler<F>(
    interval: Duration,
    rss_bytes: Arc<AtomicU64>,
    mut control_rx: RssControlReceiver,
    update_tx: watch::Sender<RssSnapshot>,
    shutdown: CancellationToken,
    mut sample_fn: F,
) where
    F: FnMut() -> Option<u64>,
{
    // A zero interval would turn the active loop into a busy loop.
    let interval = interval.max(Duration::from_millis(1));
    let mut last_published_mib = rss_bytes_to_mib(rss_bytes.load(Ordering::Relaxed));
    // The refresh generation answered last. `None` rather than the current generation, so
    // that an activation which arrives before this task is first polled is still answered.
    let mut handled_refresh_gen: Option<u64> = None;
    let mut seq: u64 = 0;

    loop {
        let state = *control_rx.rx.borrow_and_update();
        if state.active
            && let Some(bytes) = sample_fn()
        {
            rss_bytes.store(bytes, Ordering::Relaxed);
            let mib = rss_bytes_to_mib(bytes);
            if handled_refresh_gen != Some(state.refresh_gen)
                || rss_mib_changed(last_published_mib, mib)
            {
                handled_refresh_gen = Some(state.refresh_gen);
                last_published_mib = mib;
                seq = seq.wrapping_add(1);
                update_tx.send_replace(RssSnapshot { bytes, seq });
            }
        }

        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            changed = control_rx.rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep(interval), if state.active => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    const MIB: u64 = 1024 * 1024;
    const INTERVAL: Duration = Duration::from_secs(2);

    /// A sampler on Tokio's paused clock. `polls` counts every wakeup of the sampler task,
    /// `samples` every RSS read. A simulated reading of 0 stands for a failed read.
    /// Tests check half a second after a sample is due, so timer rounding cannot matter.
    struct Harness {
        control: RssTelemetryControl,
        updates: watch::Receiver<RssSnapshot>,
        reading: Arc<AtomicU64>,
        polls: Arc<AtomicUsize>,
        samples: Arc<AtomicUsize>,
        shutdown: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        fn spawn(initial: u64, reading: u64) -> Self {
            let (control, control_rx, update_tx) = rss_telemetry_channel(initial);
            let updates = update_tx.subscribe();
            let reading = Arc::new(AtomicU64::new(reading));
            let polls = Arc::new(AtomicUsize::new(0));
            let samples = Arc::new(AtomicUsize::new(0));
            let shutdown = CancellationToken::new();

            let (source, sample_counter) = (Arc::clone(&reading), Arc::clone(&samples));
            let mut sampler = Box::pin(run_rss_sampler(
                INTERVAL,
                Arc::new(AtomicU64::new(initial)),
                control_rx,
                update_tx,
                shutdown.clone(),
                move || {
                    sample_counter.fetch_add(1, Ordering::SeqCst);
                    Some(source.load(Ordering::SeqCst)).filter(|&bytes| bytes > 0)
                },
            ));
            let poll_counter = Arc::clone(&polls);
            let task = tokio::spawn(std::future::poll_fn(move |cx| {
                poll_counter.fetch_add(1, Ordering::SeqCst);
                sampler.as_mut().poll(cx)
            }));
            Self {
                control,
                updates,
                reading,
                polls,
                samples,
                shutdown,
                task,
            }
        }

        /// Moves the paused clock forward, running every timer that falls due on the way.
        async fn advance(&self, by: Duration) {
            tokio::time::sleep(by).await;
        }

        fn wakeups(&self) -> (usize, usize) {
            (
                self.polls.load(Ordering::SeqCst),
                self.samples.load(Ordering::SeqCst),
            )
        }

        fn published(&mut self) -> Option<RssSnapshot> {
            self.updates
                .has_changed()
                .unwrap()
                .then(|| *self.updates.borrow_and_update())
        }

        async fn stop(self) {
            self.shutdown.cancel();
            self.task.await.unwrap();
        }
    }

    #[test]
    fn rss_demand_tracker_coordinates_multi_window_activation_and_pauses_when_empty() {
        let (control, _rx, _tx) = rss_telemetry_channel(0);
        let mut tracker = RssDemandTracker::new(control.clone());
        assert!(!control.is_active());
        assert_eq!(control.refresh_gen(), 0);

        let w1 = tracker.allocate_slot();
        let w2 = tracker.allocate_slot();
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);

        // First window shows live RSS -> activates & requests immediate refresh.
        tracker.set_slot_visible(w1, true);
        assert!(control.is_active());
        assert_eq!(control.refresh_gen(), 1);
        assert_eq!(tracker.visible_count(), 1);

        // Redundant true on same window does not spuriously bump refresh_gen.
        tracker.set_slot_visible(w1, true);
        assert_eq!(control.refresh_gen(), 1);

        // Second window becomes visible -> stays active & triggers refresh for newly visible window.
        tracker.set_slot_visible(w2, true);
        assert!(control.is_active());
        assert_eq!(control.refresh_gen(), 2);
        assert_eq!(tracker.visible_count(), 2);

        // First window loses focus -> remains active while second window is still visible.
        tracker.set_slot_visible(w1, false);
        assert!(control.is_active());
        assert_eq!(tracker.visible_count(), 1);

        // Second window hides -> zero visible windows -> pauses completely.
        tracker.set_slot_visible(w2, false);
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);

        // Re-activate w1 and close it directly -> pauses completely.
        tracker.set_slot_visible(w1, true);
        assert!(control.is_active());
        tracker.remove_slot(w1);
        assert!(!control.is_active());
        assert_eq!(tracker.visible_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn paused_sampler_never_wakes() {
        let mut harness = Harness::spawn(40 * MIB, 55 * MIB);

        harness.advance(Duration::from_secs(3600)).await;
        assert_eq!(
            harness.wakeups(),
            (1, 0),
            "only the first poll of the task may run while paused"
        );
        assert_eq!(harness.published(), None);

        // Pausing again after use must drop the timer as well.
        harness.control.activate_and_refresh();
        harness.advance(INTERVAL * 3).await;
        assert!(harness.published().is_some());
        harness.control.set_active(false);
        harness.advance(Duration::from_millis(1)).await;
        let after_pause = harness.wakeups();
        harness.reading.store(72 * MIB, Ordering::SeqCst);
        harness.advance(Duration::from_secs(3600)).await;
        assert_eq!(harness.wakeups(), after_pause);
        assert_eq!(harness.published(), None);
        harness.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn steady_reading_is_published_once_and_a_jump_within_one_interval() {
        let mut harness = Harness::spawn(40 * MIB, 40 * MIB);

        // Activated before the task is first polled, with a reading equal to the initial one.
        harness.control.activate_and_refresh();
        harness.advance(Duration::from_millis(500)).await;
        let first = harness.published().expect("activation must publish");
        assert_eq!((first.bytes, first.seq), (40 * MIB, 1));

        // Below the threshold: sampled for a minute, never published.
        harness.reading.store(40 * MIB + 10_000, Ordering::SeqCst);
        harness.advance(Duration::from_secs(60)).await;
        assert_eq!(harness.samples.load(Ordering::SeqCst), 31);
        assert_eq!(harness.published(), None);

        // A long steady phase must not delay the next change.
        harness.reading.store(54 * MIB, Ordering::SeqCst);
        harness.advance(INTERVAL).await;
        let jump = harness
            .published()
            .expect("a jump must be published within one interval");
        assert_eq!((jump.bytes, jump.seq), (54 * MIB, 2));
        harness.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_stays_open_until_a_sample_succeeds() {
        let mut harness = Harness::spawn(40 * MIB, 0);

        harness.control.activate_and_refresh();
        harness.advance(Duration::from_millis(500)).await;
        assert_eq!(harness.samples.load(Ordering::SeqCst), 1);
        assert_eq!(harness.published(), None);

        // The reading equals the initial value, so only the open refresh can publish it.
        harness.reading.store(40 * MIB, Ordering::SeqCst);
        harness.advance(INTERVAL).await;
        let snapshot = harness
            .published()
            .expect("the refresh must be answered by the first sample that succeeds");
        assert_eq!((snapshot.bytes, snapshot.seq), (40 * MIB, 1));

        harness.advance(INTERVAL * 5).await;
        assert_eq!(harness.published(), None, "a refresh is answered only once");
        harness.stop().await;
    }
}
