//! Tests of the frame timing.

use shale_core::AppPreferences;

use super::super::ShaleUiState;
use super::super::fixtures::demo_showcase_state;
use super::super::perf::{FrameTimingTracker, PerfMetrics};

#[test]
fn perf_metrics_defaults_honestly_without_hardcoded_fps_and_chip_off_by_default() {
    let perf = PerfMetrics::default();
    assert_eq!(perf.fps, None);
    assert_eq!(perf.frame_time_ms, None);
    assert_eq!(perf.p95_frame_ms, None);
    assert_eq!(perf.fps_label(), "--");
    assert_eq!(perf.rss_label(), "-- MB");
    assert_eq!(perf.summary_label(), "Performance: -- MB · --");

    assert!(!ShaleUiState::default().show_perf_chip);
    assert!(!demo_showcase_state().show_perf_chip);
    assert!(!AppPreferences::default().show_perf_chip);
}

#[test]
fn frame_timing_tracker_measures_rolling_fps_and_p95_and_ignores_stale_gaps() {
    let mut tracker = FrameTimingTracker::new();
    assert_eq!(tracker.snapshot(), (None, None, None));

    let t0 = std::time::Instant::now();
    // First timestamp only sets the baseline; no interval yet.
    assert!(!tracker.record_frame_at(t0));
    assert_eq!(tracker.sample_count(), 0);
    assert_eq!(tracker.snapshot(), (None, None, None));

    // 19 frames at 16ms (~62.5 fps) + 1 slow frame at 50ms -> 20 samples.
    let mut cur = t0;
    for _ in 0..19 {
        cur += std::time::Duration::from_millis(16);
        assert!(tracker.record_frame_at(cur));
    }
    cur += std::time::Duration::from_millis(50);
    assert!(tracker.record_frame_at(cur));
    assert_eq!(tracker.sample_count(), 20);

    let (fps, avg_ms, p95_ms) = tracker.snapshot();
    let expected_avg = (19.0 * 16.0 + 50.0) / 20.0; // 17.7 ms
    assert!((avg_ms.unwrap() - expected_avg).abs() < 0.05);
    assert!((fps.unwrap() - (1000.0 / expected_avg)).abs() < 0.2);
    // 95th percentile of 20 samples: ceil(20 * 0.95) - 1 = 18 -> 19th sorted element (16ms)
    assert!((p95_ms.unwrap() - 16.0).abs() < 0.05);

    // Huge suspend/idle gap (> 2s) and zero-duration tick are ignored.
    cur += std::time::Duration::from_secs(5);
    assert!(!tracker.record_frame_at(cur));
    assert!(!tracker.record_frame_at(cur));
    assert_eq!(tracker.sample_count(), 20);

    // Rolling window caps at 60 samples and evicts old intervals.
    for _ in 0..60 {
        cur += std::time::Duration::from_millis(10);
        assert!(tracker.record_frame_at(cur));
    }
    assert_eq!(tracker.sample_count(), 60);
    let (fps, avg_ms, p95_ms) = tracker.snapshot();
    assert!((fps.unwrap() - 100.0).abs() < 0.5);
    assert!((avg_ms.unwrap() - 10.0).abs() < 0.05);
    assert!((p95_ms.unwrap() - 10.0).abs() < 0.05);

    // Publishing throttle allows immediate first publish, then respects min_interval.
    assert!(tracker.should_publish(cur, std::time::Duration::from_millis(250)));
    assert!(!tracker.should_publish(
        cur + std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(250),
    ));
    assert!(tracker.should_publish(
        cur + std::time::Duration::from_millis(250),
        std::time::Duration::from_millis(250),
    ));

    // Reset clears all samples cleanly.
    tracker.reset();
    assert_eq!(tracker.sample_count(), 0);
    assert_eq!(tracker.snapshot(), (None, None, None));
}
