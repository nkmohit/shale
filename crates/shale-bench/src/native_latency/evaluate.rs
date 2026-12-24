//! Checks a capture for completeness and compares it with the limits.

use shale_ui::{
    DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME, DEFAULT_MAX_WAIT_FRAMES_PER_INPUT,
    DEFAULT_STALL_THRESHOLD_MS, KEYSTROKE_DISPATCH_NATIVE, NativeLatencyBenchConfig,
    NativeLatencyCapture, NativeLatencySample, SCROLL_DISPATCH_NATIVE, SystemFrameLimit,
    dropped_frame_threshold_ms,
};

use crate::budgets::DesktopBudgets;
use crate::hardware::{HardwareInfo, is_software_rasterizer_env};
use crate::stats::SummaryStats;

use super::{
    MIN_CONTINUOUS_SCROLL_FRAMES, MIN_DISCRETE_SCROLL_SAMPLES, MIN_KEYSTROKE_SAMPLES,
    MIN_THREAD_MESSAGES, NativeLatencyBudgetEvaluation, NativeLatencyMetrics, NativeLatencyReport,
    NativeLatencyVerdict, scroll_p50_limit_ms,
};

/// Result of one check, see [`NativeLatencyBudgetEvaluation`]. A miss can count where a good
/// result does not: input that took a shortcut and was still slow is slow.
fn check_result(met: bool, can_prove_pass: bool, can_prove_miss: bool) -> Option<bool> {
    let proven = if met { can_prove_pass } else { can_prove_miss };
    proven.then_some(met)
}

/// Names every limit or scroll distance that differs from the documented run. The targets say
/// nothing about such a run, for example when a higher stall threshold hides stalls.
fn changed_limits(config: &NativeLatencyBenchConfig, budgets: &DesktopBudgets) -> Vec<String> {
    let default_budgets = DesktopBudgets::default();
    [
        (
            "stall threshold (ms)",
            config.stall_threshold_ms,
            DEFAULT_STALL_THRESHOLD_MS,
        ),
        (
            "frames to wait for an input",
            config.max_wait_frames_per_input as f64,
            DEFAULT_MAX_WAIT_FRAMES_PER_INPUT as f64,
        ),
        (
            "scroll distance per frame (px)",
            f64::from(config.continuous_scroll_px_per_frame),
            f64::from(DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME),
        ),
        (
            "keystroke p95 budget (ms)",
            budgets.keystroke_to_glyph_p95_ms,
            default_budgets.keystroke_to_glyph_p95_ms,
        ),
        (
            "scroll p50 budget (ms)",
            budgets.scroll_frame_p50_ms,
            default_budgets.scroll_frame_p50_ms,
        ),
        (
            "scroll p95 budget (ms)",
            budgets.scroll_frame_p95_ms,
            default_budgets.scroll_frame_p95_ms,
        ),
    ]
    .into_iter()
    .filter(|(_, used, default)| used != default)
    .map(|(name, used, default)| {
        format!("not a budget run: {name} was {used} instead of {default}")
    })
    .collect()
}

fn summary_from_slice(samples: &[f64]) -> Option<SummaryStats> {
    if samples.is_empty() {
        None
    } else {
        Some(SummaryStats::from_samples(samples))
    }
}

fn correlated_metric_stats(
    samples: &[NativeLatencySample],
    extract: impl Fn(&NativeLatencySample) -> f64,
) -> Option<SummaryStats> {
    let vals: Vec<f64> = samples
        .iter()
        .filter(|s| s.correlated)
        .map(extract)
        .filter(|v| v.is_finite())
        .collect();
    summary_from_slice(&vals)
}

/// Evaluates a raw [`NativeLatencyCapture`] against hardware desktop budgets and computes
/// separated presentation vs CPU-only percentile summaries.
///
/// `hardware` must describe the host that produced the capture, so pass `None` if that is not
/// certain.
#[must_use]
pub fn evaluate_native_latency_capture(
    capture: NativeLatencyCapture,
    hardware: Option<HardwareInfo>,
    binary_path: Option<String>,
    seed: Option<u64>,
    cold_start_first_frame_ms: Option<f64>,
    desktop_budgets: DesktopBudgets,
) -> NativeLatencyReport {
    let software_rasterizer = hardware
        .as_ref()
        .map(|host| is_software_rasterizer_env(&host.gpu_and_display));

    let keystroke_total = capture.keystroke_samples.len();
    let keystroke_correlated = capture
        .keystroke_samples
        .iter()
        .filter(|s| s.correlated)
        .count();
    let keystroke_skipped_unrelated_frames: usize = capture
        .keystroke_samples
        .iter()
        .map(|s| s.skipped_unrelated_frames)
        .sum();
    let keystroke_input_to_present_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.input_to_present_ms);
    let keystroke_app_latency_ms = correlated_metric_stats(
        &capture.keystroke_samples,
        NativeLatencySample::app_latency_ms,
    );
    let keystroke_display_wait_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.display_wait_ms);
    let keystroke_input_to_paint_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.input_to_paint_ms);
    let keystroke_frame_cpu_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.frame_cpu_ms);
    let keystroke_cpu_dispatch_ms =
        correlated_metric_stats(&capture.keystroke_samples, |s| s.cpu_dispatch_ms);

    let discrete_scroll_total = capture.discrete_scroll_samples.len();
    let discrete_scroll_correlated = capture
        .discrete_scroll_samples
        .iter()
        .filter(|s| s.correlated)
        .count();
    let discrete_scroll_skipped_unrelated_frames: usize = capture
        .discrete_scroll_samples
        .iter()
        .map(|s| s.skipped_unrelated_frames)
        .sum();
    let discrete_scroll_input_to_present_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.input_to_present_ms);
    let discrete_scroll_app_latency_ms = correlated_metric_stats(
        &capture.discrete_scroll_samples,
        NativeLatencySample::app_latency_ms,
    );
    let discrete_scroll_input_to_paint_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.input_to_paint_ms);
    let discrete_scroll_frame_cpu_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.frame_cpu_ms);
    let discrete_scroll_cpu_dispatch_ms =
        correlated_metric_stats(&capture.discrete_scroll_samples, |s| s.cpu_dispatch_ms);

    let continuous_scroll_frame_interval_ms =
        summary_from_slice(&capture.continuous_scroll.frame_intervals_ms);
    let continuous_scroll_frame_cpu_ms =
        summary_from_slice(&capture.continuous_scroll.frame_cpu_ms);
    let continuous_scroll_effective_fps_p50 = continuous_scroll_frame_interval_ms
        .filter(|s| s.p50.is_finite() && s.p50 > 0.0)
        .map(|s| 1_000.0 / s.p50);

    let metrics = NativeLatencyMetrics {
        keystroke_input_to_present_ms,
        keystroke_app_latency_ms,
        keystroke_display_wait_ms,
        keystroke_input_to_paint_ms,
        keystroke_frame_cpu_ms,
        keystroke_cpu_dispatch_ms,
        keystroke_correlated,
        keystroke_total,
        keystroke_skipped_unrelated_frames,
        discrete_scroll_input_to_present_ms,
        discrete_scroll_app_latency_ms,
        discrete_scroll_input_to_paint_ms,
        discrete_scroll_frame_cpu_ms,
        discrete_scroll_cpu_dispatch_ms,
        discrete_scroll_correlated,
        discrete_scroll_total,
        discrete_scroll_skipped_unrelated_frames,
        continuous_scroll_frame_interval_ms,
        continuous_scroll_frame_cpu_ms,
        continuous_scroll_effective_fps_p50,
        continuous_scroll_stalls_over_threshold: capture.continuous_scroll.stalls_over_threshold,
        continuous_scroll_estimated_dropped_frames: capture
            .continuous_scroll
            .estimated_dropped_frames,
        continuous_scroll_position_changes: capture.continuous_scroll.scroll_position_changes,
    };

    let refresh_interval_ms = capture
        .display_refresh_interval_ms
        .filter(|ms| ms.is_finite() && *ms > 0.0);

    // Conditions that leave the timings of the whole run unproven, whether good or bad.
    let mut incomplete_reasons = changed_limits(&capture.config, &desktop_budgets);
    if capture.message_count < MIN_THREAD_MESSAGES {
        incomplete_reasons.push(format!(
            "the measured thread had only {} messages, the targets need at least {MIN_THREAD_MESSAGES}",
            capture.message_count
        ));
    }
    // X11 reports no rate and paces frames by a timer that may not match the window's display.
    if refresh_interval_ms.is_none() {
        incomplete_reasons.push("the display refresh rate is unknown".to_owned());
    }
    for limit in &capture.system_frame_limits {
        incomplete_reasons.push(
            match limit {
                SystemFrameLimit::WindowInactive => {
                    "the window was in the background, where frames are held back"
                }
                SystemFrameLimit::LowPowerMode => {
                    "the system was in Low Power Mode, where frames are held back"
                }
                SystemFrameLimit::ThermalPressure => {
                    "the system was too hot, so frames were held back"
                }
            }
            .to_owned(),
        );
    }
    let run_unproven = !incomplete_reasons.is_empty();

    // Keystrokes.
    let mut keystroke_failures = Vec::new();
    let mut keystroke_incomplete = Vec::new();
    let keystrokes_unproven = run_unproven || keystroke_total < MIN_KEYSTROKE_SAMPLES;
    if keystroke_total < MIN_KEYSTROKE_SAMPLES {
        keystroke_incomplete.push(format!(
            "only {keystroke_total} keystrokes were measured, the target needs at least {MIN_KEYSTROKE_SAMPLES}"
        ));
    }
    if !capture.characters_in_order {
        keystroke_failures.push(format!(
            "typed characters out of order (expected {:?}, observed {:?})",
            capture.expected_typed_text, capture.observed_typed_text
        ));
    }

    let every_keystroke_correlated = keystroke_correlated == keystroke_total;
    if !every_keystroke_correlated {
        let miss = format!(
            "only {keystroke_correlated}/{keystroke_total} keystrokes correlated with presented frames"
        );
        if keystrokes_unproven {
            keystroke_incomplete.push(miss);
        } else {
            keystroke_failures.push(miss);
        }
    }

    // The fallback writes the expected text itself, so order and correlation prove nothing.
    if capture.keystroke_dispatch_mode != KEYSTROKE_DISPATCH_NATIVE {
        keystroke_incomplete.push(format!(
            "keystrokes did not reach the composer through GPUI input dispatch (mode `{}`)",
            capture.keystroke_dispatch_mode
        ));
    }
    if capture.config.discrete_input_gap_ms == 0 {
        keystroke_incomplete.push(
            "inputs were dispatched on the display tick itself (`discrete_input_gap_ms` is 0), so the refresh wait was not sampled"
                .to_owned(),
        );
    }

    let keystroke_p95_budget_ms = desktop_budgets.keystroke_to_glyph_p95_ms;
    let keystroke_p95_met = keystroke_input_to_present_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= keystroke_p95_budget_ms);
    let mut keystroke_miss_counts = false;
    // Without any correlated sample, the count or the correlation above is already reported.
    if !keystroke_p95_met
        && let (Some(present), Some(app)) =
            (keystroke_input_to_present_ms, keystroke_app_latency_ms)
    {
        let miss = format!(
            "keystroke-to-present p95 {:.2} ms exceeded {keystroke_p95_budget_ms:.1} ms hardware target (p50 {:.2} ms, p95 without the display refresh wait {:.2} ms)",
            present.p95, present.p50, app.p95
        );
        match refresh_interval_ms {
            _ if keystrokes_unproven => keystroke_incomplete.push(miss),
            // Input arrives at any point of the refresh cycle, so the p95 wait alone
            // is 95% of an interval. Where that exceeds the target (60 Hz), no app
            // could meet it, and only the app's own share can be judged.
            Some(interval_ms)
                if interval_ms * 0.95 > keystroke_p95_budget_ms
                    && app.p95 <= keystroke_p95_budget_ms =>
            {
                keystroke_incomplete.push(format!(
                    "{miss}; a {:.0} Hz display cannot show the target, measure on 120 Hz or faster",
                    1_000.0 / interval_ms
                ));
            }
            _ => {
                keystroke_miss_counts = true;
                keystroke_failures.push(miss);
            }
        }
    }
    let keystrokes_can_pass = !run_unproven && keystroke_incomplete.is_empty();
    let keystroke_present_within_budget = check_result(
        keystroke_p95_met,
        // A lost keystroke has no latency, so the rest cannot show that the p95 is met.
        keystrokes_can_pass && every_keystroke_correlated,
        keystroke_miss_counts,
    );
    let keystroke_ordered = check_result(capture.characters_in_order, keystrokes_can_pass, true);
    let keystroke_all_correlated = check_result(
        every_keystroke_correlated,
        keystrokes_can_pass,
        !keystrokes_unproven,
    );
    let keystroke_verdict =
        NativeLatencyVerdict::from_findings(!keystroke_failures.is_empty(), !keystrokes_can_pass);

    // Discrete one-page scrolls.
    let mut discrete_failures = Vec::new();
    let mut discrete_incomplete = Vec::new();
    let discrete_unproven = run_unproven || discrete_scroll_total < MIN_DISCRETE_SCROLL_SAMPLES;
    if discrete_scroll_total < MIN_DISCRETE_SCROLL_SAMPLES {
        discrete_incomplete.push(format!(
            "only {discrete_scroll_total} discrete one-page scrolls were measured, the check needs at least {MIN_DISCRETE_SCROLL_SAMPLES}"
        ));
    }
    let every_scroll_correlated = discrete_scroll_correlated == discrete_scroll_total;
    if !every_scroll_correlated {
        let miss = format!(
            "only {discrete_scroll_correlated}/{discrete_scroll_total} discrete one-page scrolls correlated with presented frames"
        );
        // A thread that fits into the window has nowhere to scroll, so its inputs never change a
        // frame.
        if discrete_unproven {
            discrete_incomplete.push(miss);
        } else {
            discrete_failures.push(miss);
        }
    }
    // The fallback moves the thread itself, so a frame that shows the move proves no wheel input.
    // The capture has one mode for both scroll parts.
    let scroll_bypassed_gpui =
        (capture.scroll_dispatch_mode != SCROLL_DISPATCH_NATIVE).then(|| {
            format!(
                "scrolling did not go through GPUI wheel events (mode `{}`)",
                capture.scroll_dispatch_mode
            )
        });
    let discrete_can_pass =
        !run_unproven && discrete_incomplete.is_empty() && scroll_bypassed_gpui.is_none();
    let discrete_scroll_all_correlated = check_result(
        every_scroll_correlated,
        discrete_can_pass,
        !discrete_unproven,
    );
    let discrete_scroll_verdict =
        NativeLatencyVerdict::from_findings(!discrete_failures.is_empty(), !discrete_can_pass);

    // Continuous scroll.
    let mut scroll_failures = Vec::new();
    let mut scroll_incomplete = Vec::new();
    let frames_measured = capture.continuous_scroll.frame_intervals_ms.len();
    let scroll_unproven = run_unproven || frames_measured < MIN_CONTINUOUS_SCROLL_FRAMES;
    if frames_measured < MIN_CONTINUOUS_SCROLL_FRAMES {
        scroll_incomplete.push(format!(
            "only {frames_measured} continuous-scroll frames were measured, the target needs at least {MIN_CONTINUOUS_SCROLL_FRAMES}"
        ));
    }
    scroll_incomplete.extend(scroll_bypassed_gpui);
    // Every driven frame scrolls, so a burst that mostly stood still timed idle frames.
    let frames_driven = capture.continuous_scroll.frames_driven;
    let position_changes = capture.continuous_scroll.scroll_position_changes;
    if position_changes == 0 || position_changes * 2 < frames_driven {
        scroll_incomplete.push(format!(
            "continuous scroll moved the thread in only {position_changes} of {frames_driven} frames"
        ));
    }

    let scroll_p50_budget_ms = desktop_budgets.scroll_frame_p50_ms;
    let scroll_p50_limit_ms = scroll_p50_limit_ms(scroll_p50_budget_ms);
    let scroll_p95_budget_ms = desktop_budgets.scroll_frame_p95_ms;
    let scroll_p50_met = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p50.is_finite() && s.p50 <= scroll_p50_limit_ms);
    let scroll_p95_met = continuous_scroll_frame_interval_ms
        .is_some_and(|s| s.p95.is_finite() && s.p95 <= scroll_p95_budget_ms);
    let no_active_stalls = capture.continuous_scroll.stalls_over_threshold == 0;

    if let Some(s) = continuous_scroll_frame_interval_ms {
        let mut scroll_misses = Vec::new();
        if !scroll_p50_met {
            scroll_misses.push(format!(
                "continuous scroll p50 {:.2} ms exceeded {scroll_p50_budget_ms:.1} ms hardware target (limit {scroll_p50_limit_ms:.2} ms)",
                s.p50
            ));
        }
        if !scroll_p95_met {
            scroll_misses.push(format!(
                "continuous scroll p95 {:.2} ms exceeded {scroll_p95_budget_ms:.1} ms hardware target",
                s.p95
            ));
        }
        if !no_active_stalls {
            scroll_misses.push(format!(
                "detected {} active continuous-scroll stall(s) > {:.1} ms (max {:.2} ms)",
                capture.continuous_scroll.stalls_over_threshold,
                capture.continuous_scroll.stall_threshold_ms,
                s.max
            ));
        }
        // A display slower than the target paces even a perfect app over it. That leaves the
        // target unproven as long as the app kept up with the display.
        let slow_display_ms = refresh_interval_ms.filter(|interval_ms| {
            *interval_ms > scroll_p50_limit_ms
                && s.p95 <= dropped_frame_threshold_ms(refresh_interval_ms)
                && no_active_stalls
        });
        if scroll_unproven {
            scroll_incomplete.extend(scroll_misses);
        } else if let Some(interval_ms) = slow_display_ms {
            let refresh_hz = 1_000.0 / interval_ms;
            scroll_incomplete.extend(
                scroll_misses.into_iter().map(|miss| {
                    format!("{miss}; the display refreshes at only {refresh_hz:.0} Hz")
                }),
            );
        } else {
            scroll_failures.extend(scroll_misses);
        }
    }
    let scroll_can_pass = !run_unproven && scroll_incomplete.is_empty();
    // The misses were sorted together above, so they all count or none does.
    let scroll_miss_counts = !scroll_failures.is_empty();
    let continuous_scroll_p50_within_budget =
        check_result(scroll_p50_met, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_p95_within_budget =
        check_result(scroll_p95_met, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_zero_active_stalls =
        check_result(no_active_stalls, scroll_can_pass, scroll_miss_counts);
    let continuous_scroll_verdict =
        NativeLatencyVerdict::from_findings(scroll_miss_counts, !scroll_can_pass);

    let failure_reasons = [keystroke_failures, discrete_failures, scroll_failures].concat();
    incomplete_reasons.extend(keystroke_incomplete);
    incomplete_reasons.extend(discrete_incomplete);
    incomplete_reasons.extend(scroll_incomplete);

    let verdict = NativeLatencyVerdict::from_findings(
        !failure_reasons.is_empty(),
        !incomplete_reasons.is_empty(),
    );
    let passed = verdict == NativeLatencyVerdict::Pass;

    NativeLatencyReport {
        hardware,
        software_rasterizer,
        binary_path,
        seed,
        cold_start_first_frame_ms,
        metrics,
        evaluation: NativeLatencyBudgetEvaluation {
            keystroke_p95_budget_ms,
            scroll_p50_budget_ms,
            scroll_p50_limit_ms,
            scroll_p95_budget_ms,
            keystroke_present_within_budget,
            keystroke_ordered,
            keystroke_all_correlated,
            discrete_scroll_all_correlated,
            continuous_scroll_p50_within_budget,
            continuous_scroll_p95_within_budget,
            continuous_scroll_zero_active_stalls,
            keystroke_verdict,
            discrete_scroll_verdict,
            continuous_scroll_verdict,
            verdict,
            passed,
            failure_reasons,
            incomplete_reasons,
        },
        desktop_budgets,
        capture,
    }
}
