use std::fs;
use std::path::Path;

use shale_ui::{
    ActiveScrollStall, ContinuousScrollCapture, KEYSTROKE_DISPATCH_NATIVE,
    NATIVE_LATENCY_SCHEMA_VERSION, NativeLatencyBenchConfig, NativeLatencyCapture,
    NativeLatencySample, SCROLL_DISPATCH_NATIVE, SystemFrameLimit,
};
use tempfile::TempDir;

use crate::budgets::DesktopBudgets;
use crate::hardware::HardwareInfo;
use crate::seed::{DEFAULT_SEED, SeedConfig, seed_sqlite_database};

use super::evaluate::evaluate_native_latency_capture;
use super::report::{format_native_latency_json, format_native_latency_markdown};
use super::run::{load_and_evaluate_capture_file, native_latency_seed_config, stage_database};
use super::{
    MIN_DISCRETE_SCROLL_SAMPLES, NativeLatencyBudgetEvaluation, NativeLatencyHarnessConfig,
    NativeLatencyReport, NativeLatencyVerdict, SCROLL_P50_LIMIT_EXPLANATION,
};

fn sample_capture(
    keystroke_present_ms: &[f64],
    continuous_intervals_ms: &[f64],
    characters_in_order: bool,
) -> NativeLatencyCapture {
    let keystroke_samples: Vec<NativeLatencySample> = keystroke_present_ms
        .iter()
        .enumerate()
        .map(|(i, &present_ms)| NativeLatencySample {
            index: i,
            cpu_dispatch_ms: 0.15,
            frame_cpu_ms: 0.9,
            input_to_paint_ms: (present_ms - 4.0).max(0.5),
            input_to_present_ms: present_ms,
            display_wait_ms: (present_ms - 5.0).clamp(0.0, 8.333),
            skipped_unrelated_frames: usize::from(i % 4 == 0),
            correlated: true,
            detail: "a".to_owned(),
        })
        .collect();

    let discrete_scroll_samples: Vec<NativeLatencySample> = (0..MIN_DISCRETE_SCROLL_SAMPLES)
        .map(|i| NativeLatencySample {
            index: i,
            cpu_dispatch_ms: 0.25,
            frame_cpu_ms: 1.4,
            input_to_paint_ms: 3.1,
            input_to_present_ms: 9.8,
            display_wait_ms: 6.0,
            skipped_unrelated_frames: 0,
            correlated: true,
            detail: format!("{}->{}", 9900 - i * 10, 9890 - i * 10),
        })
        .collect();

    let mut active_stalls = Vec::new();
    let mut stalls_over = 0usize;
    let mut dropped = 0usize;
    for (idx, &ms) in continuous_intervals_ms.iter().enumerate() {
        if ms > 12.0 {
            stalls_over += 1;
            active_stalls.push(ActiveScrollStall {
                frame_index: idx,
                interval_ms: ms,
                frame_cpu_ms: 1.5,
                scroll_top_item_ix: 5000usize.saturating_sub(idx * 2),
            });
        }
        if ms > 12.5 {
            dropped += 1;
        }
    }

    NativeLatencyCapture {
        schema_version: NATIVE_LATENCY_SCHEMA_VERSION,
        captured_at_utc: "2026-01-02T03:04:05Z".to_owned(),
        clock_domain: "std::time::Instant".to_owned(),
        present_boundary_method: shale_ui::PRESENT_BOUNDARY_METHOD.to_owned(),
        platform: "macos".to_owned(),
        arch: "aarch64".to_owned(),
        build_profile: "release".to_owned(),
        message_count: 10_000,
        viewport_width_px: 1440.0,
        viewport_height_px: 900.0,
        display_refresh_interval_ms: Some(8.333),
        display_refresh_hz: Some(120.0),
        system_frame_limits: Vec::new(),
        keystroke_dispatch_mode: KEYSTROKE_DISPATCH_NATIVE.to_owned(),
        scroll_dispatch_mode: SCROLL_DISPATCH_NATIVE.to_owned(),
        config: NativeLatencyBenchConfig::default(),
        expected_typed_text: "shale".to_owned(),
        observed_typed_text: if characters_in_order {
            "shale".to_owned()
        } else {
            "sha".to_owned()
        },
        characters_in_order,
        keystroke_samples,
        discrete_scroll_samples,
        continuous_scroll: ContinuousScrollCapture {
            frames_driven: continuous_intervals_ms.len(),
            frame_intervals_ms: continuous_intervals_ms.to_vec(),
            frame_cpu_ms: vec![1.2; continuous_intervals_ms.len()],
            stall_threshold_ms: 12.0,
            dropped_frame_threshold_ms: 12.5,
            stalls_over_threshold: stalls_over,
            estimated_dropped_frames: dropped,
            scroll_position_changes: continuous_intervals_ms.len(),
            active_stalls,
        },
    }
}

#[test]
fn evaluate_capture_passes_when_all_hardware_budgets_met() {
    let capture = sample_capture(
        &[6.5, 7.1, 7.8, 8.2, 9.4].repeat(4),
        &[8.2, 8.3, 8.3, 8.4, 8.3, 8.5].repeat(20),
        true,
    );
    let report = evaluate_native_latency_capture(
        capture,
        Some(HardwareInfo::detect()),
        Some("target/release/shale".to_owned()),
        Some(DEFAULT_SEED),
        Some(95.0),
        DesktopBudgets::default(),
    );
    assert!(
        report.evaluation.passed,
        "expected pass: {:?}",
        report.evaluation
    );
    assert_eq!(
        report.evaluation.keystroke_present_within_budget,
        Some(true)
    );
    assert_eq!(
        report.evaluation.continuous_scroll_p50_within_budget,
        Some(true)
    );
    assert_eq!(
        report.evaluation.continuous_scroll_p95_within_budget,
        Some(true)
    );
    assert_eq!(
        report.evaluation.continuous_scroll_zero_active_stalls,
        Some(true)
    );

    let md = format_native_latency_markdown(&report);
    assert!(md.contains("Native Frame-Presentation Latency"));
    assert!(md.contains("CPU-Only Timing Breakdown (Strictly Separate from Presentation)"));
    assert!(md.contains("No active stalls exceeding 12.0 ms"));
    assert!(md.contains("std::time::Instant"));

    let json = format_native_latency_json(&report).expect("format json");
    let parsed: NativeLatencyReport = serde_json::from_str(&json).expect("parse json");
    assert_eq!(parsed.evaluation, report.evaluation);
}

#[test]
fn evaluate_capture_flags_keystroke_budget_and_active_scroll_stalls() {
    let capture = sample_capture(
        &[21.0, 22.1, 23.0, 26.3, 22.0].repeat(4),
        &[[8.3; 118].as_slice(), &[18.7, 25.4]].concat(),
        true,
    );
    let report = evaluate_native_latency_capture(
        capture,
        Some(HardwareInfo::detect()),
        Some("target/release/shale".to_owned()),
        Some(DEFAULT_SEED),
        None,
        DesktopBudgets::default(),
    );
    assert!(!report.evaluation.passed);
    assert_eq!(
        report.evaluation.keystroke_present_within_budget,
        Some(false)
    );
    assert_eq!(
        report.evaluation.continuous_scroll_zero_active_stalls,
        Some(false)
    );
    assert_eq!(report.metrics.continuous_scroll_stalls_over_threshold, 2);
    assert_eq!(report.capture.continuous_scroll.active_stalls.len(), 2);

    let md = format_native_latency_markdown(&report);
    assert!(md.contains("Active Continuous-Scroll Stalls"));
    assert!(md.contains("18.700"));
    assert!(md.contains("25.400"));
    assert!(md.contains("Budget Findings"));
}

fn evaluate(capture: NativeLatencyCapture) -> NativeLatencyBudgetEvaluation {
    evaluate_native_latency_capture(
        capture,
        Some(HardwareInfo::detect()),
        Some("target/release/shale".to_owned()),
        Some(DEFAULT_SEED),
        None,
        DesktopBudgets::default(),
    )
    .evaluation
}

#[test]
fn perfect_120hz_scroll_passes_and_a_slower_pace_fails() {
    let perfect = evaluate(sample_capture(&[7.0; 20], &[1_000.0 / 120.0; 120], true));
    assert_eq!(perfect.verdict, NativeLatencyVerdict::Pass, "{perfect:?}");
    // The documented budget itself is unchanged.
    assert_eq!(perfect.scroll_p50_budget_ms, 8.3);
    assert!((perfect.scroll_p50_limit_ms - 8.5).abs() < 1e-9);

    // 116 FPS on a 120 Hz display is a real miss, not timer jitter.
    let slower = evaluate(sample_capture(&[7.0; 20], &[8.6; 120], true));
    assert_eq!(slower.verdict, NativeLatencyVerdict::Fail);
    assert_eq!(slower.continuous_scroll_verdict, NativeLatencyVerdict::Fail);
    assert_eq!(slower.keystroke_verdict, NativeLatencyVerdict::Pass);
}

#[test]
fn fallback_input_or_a_motionless_scroll_is_never_a_pass() {
    let good = || sample_capture(&[7.0; 20], &[8.2; 120], true);
    assert!(evaluate(good()).passed);

    let mut typed_by_fallback = good();
    typed_by_fallback.keystroke_dispatch_mode = "composer_state_fallback".to_owned();
    let mut scrolled_by_fallback = good();
    scrolled_by_fallback.scroll_dispatch_mode = "scroller_state_fallback".to_owned();
    let mut motionless = good();
    motionless.continuous_scroll.scroll_position_changes = 0;
    let mut mostly_motionless = good();
    mostly_motionless.continuous_scroll.scroll_position_changes = 30;
    let mut locked_to_ticks = good();
    locked_to_ticks.config.discrete_input_gap_ms = 0;

    for (capture, reason) in [
        (typed_by_fallback, "composer_state_fallback"),
        (scrolled_by_fallback, "scroller_state_fallback"),
        (motionless, "only 0 of 120 frames"),
        (mostly_motionless, "only 30 of 120 frames"),
        (locked_to_ticks, "display tick itself"),
    ] {
        let evaluation = evaluate(capture);
        assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
        assert!(!evaluation.passed);
        assert!(
            evaluation
                .incomplete_reasons
                .iter()
                .any(|r| r.contains(reason)),
            "missing {reason:?}: {evaluation:?}"
        );
    }
}

#[test]
fn slow_or_unknown_display_is_incomplete_unless_the_app_itself_is_slow() {
    let on_display = |refresh_ms: Option<f64>, app_ms: f64, wait_ms: f64, interval_ms: f64| {
        let mut capture = sample_capture(&[app_ms + wait_ms; 20], &[interval_ms; 120], true);
        for sample in &mut capture.keystroke_samples {
            sample.display_wait_ms = wait_ms;
        }
        capture.display_refresh_interval_ms = refresh_ms;
        capture.display_refresh_hz = refresh_ms.map(|ms| 1_000.0 / ms);
        // What the probe records on such a display.
        let threshold = shale_ui::active_stall_threshold_ms(12.0, refresh_ms);
        let stalled = interval_ms > threshold;
        capture.continuous_scroll.stall_threshold_ms = threshold;
        capture.continuous_scroll.stalls_over_threshold = usize::from(stalled) * 120;
        capture.continuous_scroll.active_stalls.clear();
        evaluate(capture)
    };

    let healthy_60hz = on_display(Some(16.667), 3.0, 15.0, 16.667);
    assert_eq!(healthy_60hz.verdict, NativeLatencyVerdict::Incomplete);
    assert!(healthy_60hz.failure_reasons.is_empty(), "{healthy_60hz:?}");

    let slow_app_60hz = on_display(Some(16.667), 11.0, 15.0, 33.3);
    assert_eq!(slow_app_60hz.keystroke_verdict, NativeLatencyVerdict::Fail);
    assert_eq!(
        slow_app_60hz.continuous_scroll_verdict,
        NativeLatencyVerdict::Fail
    );

    // On 120 Hz the target is reachable, so the whole latency counts, wait included.
    let late_120hz = on_display(Some(8.333), 4.0, 7.9, 8.333);
    assert_eq!(late_120hz.keystroke_verdict, NativeLatencyVerdict::Fail);

    let unknown = on_display(None, 18.0, 0.0, 16.667);
    assert_eq!(unknown.verdict, NativeLatencyVerdict::Incomplete);
    assert!(unknown.failure_reasons.is_empty(), "{unknown:?}");

    // Good numbers prove nothing either while the rate is unknown.
    let unknown_but_fast = on_display(None, 7.0, 0.0, 8.333);
    assert_eq!(unknown_but_fast.keystroke_present_within_budget, None);
    assert_eq!(unknown_but_fast.continuous_scroll_p50_within_budget, None);
    assert_eq!(unknown_but_fast.verdict, NativeLatencyVerdict::Incomplete);
    assert_eq!(
        unknown_but_fast.incomplete_reasons,
        ["the display refresh rate is unknown"]
    );
}

#[test]
fn too_small_a_workload_is_incomplete_whether_fast_or_slow() {
    use NativeLatencyVerdict::{Fail, Incomplete, Pass};

    let run = |messages, keystrokes: usize, frames: usize, keystroke_ms: f64, interval_ms: f64| {
        let mut capture = sample_capture(
            &vec![keystroke_ms; keystrokes],
            &vec![interval_ms; frames],
            true,
        );
        capture.message_count = messages;
        let evaluation = evaluate(capture);
        assert_eq!(evaluation.passed, evaluation.verdict == Pass);
        (
            evaluation.keystroke_verdict,
            evaluation.continuous_scroll_verdict,
            evaluation.verdict,
        )
    };
    let (fast, slow) = ((7.0, 8.333), (25.0, 20.0));

    // Exactly the minimum is enough for a verdict.
    assert_eq!(run(10_000, 20, 120, fast.0, fast.1), (Pass, Pass, Pass));
    assert_eq!(run(10_000, 20, 120, slow.0, slow.1), (Fail, Fail, Fail));

    for (keystroke_ms, interval_ms) in [fast, slow] {
        let (_, _, few_messages) = run(9_999, 20, 120, keystroke_ms, interval_ms);
        assert_eq!(few_messages, Incomplete);
        let (few_keystrokes, _, _) = run(10_000, 19, 120, keystroke_ms, interval_ms);
        assert_eq!(few_keystrokes, Incomplete);
        let (_, few_frames, _) = run(10_000, 20, 119, keystroke_ms, interval_ms);
        assert_eq!(few_frames, Incomplete);
    }
    assert_eq!(run(10_000, 19, 120, fast.0, fast.1).2, Incomplete);
    assert_eq!(run(10_000, 20, 119, fast.0, fast.1).2, Incomplete);
    assert_eq!(run(10_000, 0, 0, 0.0, 0.0).2, Incomplete);
}

#[test]
fn inputs_without_a_frame_fail_only_when_the_run_can_prove_it() {
    use NativeLatencyVerdict::{Fail, Incomplete};

    // What the probe records for an input that times out.
    let lose = |samples: &mut Vec<NativeLatencySample>| {
        for sample in samples {
            sample.correlated = false;
        }
    };
    let evaluate_report = |capture| {
        evaluate_native_latency_capture(capture, None, None, None, None, DesktopBudgets::default())
    };
    let scroll_row = |report: &NativeLatencyReport| {
        format_native_latency_markdown(report)
            .lines()
            .find(|line| line.starts_with("| **Discrete 1-Page Scroll -> Frame Presented** |"))
            .expect("discrete scroll row")
            .to_owned()
    };

    // A short chat that fits into the window: nothing can scroll.
    let mut short_chat = sample_capture(&[7.0; 20], &[8.333; 120], true);
    short_chat.message_count = 2;
    short_chat.continuous_scroll.scroll_position_changes = 0;
    lose(&mut short_chat.discrete_scroll_samples);
    let report = evaluate_report(short_chat.clone());
    let evaluation = &report.evaluation;
    assert_eq!(evaluation.verdict, Incomplete, "{evaluation:?}");
    assert_eq!(evaluation.discrete_scroll_verdict, Incomplete);
    assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
    assert!(
        evaluation
            .incomplete_reasons
            .iter()
            .any(|r| r.contains("only 0/30 discrete one-page scrolls"))
    );
    assert!(scroll_row(&report).ends_with("| **INCOMPLETE** |"));

    // The same rule for keystrokes, in a short chat and with too few samples.
    lose(&mut short_chat.keystroke_samples);
    let mut few_keystrokes = sample_capture(&[7.0; 19], &[8.333; 120], true);
    lose(&mut few_keystrokes.keystroke_samples);
    for capture in [short_chat, few_keystrokes] {
        let evaluation = evaluate(capture);
        assert_eq!(evaluation.keystroke_verdict, Incomplete);
        assert_eq!(evaluation.verdict, Incomplete);
        assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
    }

    // In a full-size run, a lost input is the app's fault.
    let mut lost_scrolls = sample_capture(&[7.0; 20], &[8.333; 120], true);
    lose(&mut lost_scrolls.discrete_scroll_samples);
    let report = evaluate_report(lost_scrolls);
    assert_eq!(report.evaluation.discrete_scroll_verdict, Fail);
    assert_eq!(report.evaluation.verdict, Fail);
    assert!(scroll_row(&report).ends_with("| **FAIL** |"));

    let mut lost_keystrokes = sample_capture(&[7.0; 20], &[8.333; 120], true);
    lose(&mut lost_keystrokes.keystroke_samples);
    let evaluation = evaluate(lost_keystrokes);
    assert_eq!(evaluation.keystroke_verdict, Fail);
    assert_eq!(evaluation.verdict, Fail);
}

/// Every state of the keystrokes with every state of both scroll parts, in a run that can
/// prove a result and in runs that cannot. No field may say more than was measured.
#[test]
fn no_field_of_any_part_says_more_than_was_measured() {
    use NativeLatencyVerdict::{Fail, Incomplete, Pass};
    type Change = fn(&mut NativeLatencyCapture);
    const YES: Option<bool> = Some(true);
    const NO: Option<bool> = Some(false);

    fn slow_keys(c: &mut NativeLatencyCapture) {
        for sample in &mut c.keystroke_samples {
            sample.input_to_present_ms = 25.0;
        }
    }
    fn lose_key(c: &mut NativeLatencyCapture) {
        c.keystroke_samples[3].correlated = false;
    }
    fn wrong_text(c: &mut NativeLatencyCapture) {
        c.observed_typed_text = "shlae".to_owned();
        c.characters_in_order = false;
    }
    fn fallback_keys(c: &mut NativeLatencyCapture) {
        c.keystroke_dispatch_mode = "composer_state_fallback".to_owned();
    }
    fn slow_frames(c: &mut NativeLatencyCapture) {
        c.continuous_scroll.frame_intervals_ms = vec![20.0; 120];
        c.continuous_scroll.stalls_over_threshold = 120;
    }
    fn lose_scroll(c: &mut NativeLatencyCapture) {
        c.discrete_scroll_samples[3].correlated = false;
    }
    fn fallback_scroll(c: &mut NativeLatencyCapture) {
        c.scroll_dispatch_mode = "scroller_state_fallback".to_owned();
    }
    fn motionless(c: &mut NativeLatencyCapture) {
        c.continuous_scroll.scroll_position_changes = 0;
    }

    // Changes, verdict, then the checks: p95 within budget, text in order, all correlated.
    type KeystrokeState<'a> = (
        &'a str,
        &'a [Change],
        NativeLatencyVerdict,
        [Option<bool>; 3],
    );
    let keystroke_states: [KeystrokeState<'_>; 14] = [
        ("measured", &[], Pass, [YES, YES, YES]),
        ("slow", &[slow_keys], Fail, [NO, YES, YES]),
        ("lost", &[lose_key], Fail, [None, YES, NO]),
        ("slow, lost", &[slow_keys, lose_key], Fail, [NO, YES, NO]),
        ("wrong", &[wrong_text], Fail, [YES, NO, YES]),
        ("slow, wrong", &[slow_keys, wrong_text], Fail, [NO, NO, YES]),
        ("fallback", &[fallback_keys], Incomplete, [None; 3]),
        (
            "fallback, slow",
            &[fallback_keys, slow_keys],
            Fail,
            [NO, None, None],
        ),
        (
            "fallback, lost",
            &[fallback_keys, lose_key],
            Fail,
            [None, None, NO],
        ),
        (
            "fallback, wrong",
            &[fallback_keys, wrong_text],
            Fail,
            [None, NO, None],
        ),
        (
            "on the tick",
            &[|c| c.config.discrete_input_gap_ms = 0],
            Incomplete,
            [None; 3],
        ),
        (
            "on the tick, slow",
            &[|c| c.config.discrete_input_gap_ms = 0, slow_keys],
            Fail,
            [NO, None, None],
        ),
        (
            "too few, slow",
            &[slow_keys, |c| c.keystroke_samples.truncate(19)],
            Incomplete,
            [None; 3],
        ),
        (
            "none",
            &[|c| c.keystroke_samples.clear()],
            Incomplete,
            [None; 3],
        ),
    ];
    // Changes, one-page verdict and check (all correlated), then the continuous verdict and
    // its checks: p50, p95, no stalls.
    type ScrollState<'a> = (
        &'a str,
        &'a [Change],
        (NativeLatencyVerdict, Option<bool>),
        (NativeLatencyVerdict, [Option<bool>; 3]),
    );
    let scroll_states: [ScrollState; 13] = [
        ("measured", &[], (Pass, YES), (Pass, [YES; 3])),
        ("slow", &[slow_frames], (Pass, YES), (Fail, [NO; 3])),
        (
            "stalled",
            &[|c| c.continuous_scroll.stalls_over_threshold = 1],
            (Pass, YES),
            (Fail, [YES, YES, NO]),
        ),
        ("lost", &[lose_scroll], (Fail, NO), (Pass, [YES; 3])),
        (
            "slow, lost",
            &[slow_frames, lose_scroll],
            (Fail, NO),
            (Fail, [NO; 3]),
        ),
        (
            "motionless",
            &[motionless],
            (Pass, YES),
            (Incomplete, [None; 3]),
        ),
        (
            "motionless, slow",
            &[motionless, slow_frames],
            (Pass, YES),
            (Fail, [NO; 3]),
        ),
        (
            "fallback",
            &[fallback_scroll],
            (Incomplete, None),
            (Incomplete, [None; 3]),
        ),
        (
            "fallback, slow",
            &[fallback_scroll, slow_frames],
            (Incomplete, None),
            (Fail, [NO; 3]),
        ),
        (
            "fallback, lost",
            &[fallback_scroll, lose_scroll],
            (Fail, NO),
            (Incomplete, [None; 3]),
        ),
        (
            "too few one-page scrolls",
            &[|c| c.discrete_scroll_samples.truncate(29)],
            (Incomplete, None),
            (Pass, [YES; 3]),
        ),
        (
            "too few one-page scrolls, lost",
            &[lose_scroll, |c| c.discrete_scroll_samples.truncate(29)],
            (Incomplete, None),
            (Pass, [YES; 3]),
        ),
        (
            "none",
            &[
                |c| c.discrete_scroll_samples.clear(),
                |c| c.continuous_scroll.frame_intervals_ms.clear(),
            ],
            (Incomplete, None),
            (Incomplete, [None; 3]),
        ),
    ];
    // The last three can prove nothing but wrong text.
    let runs: [(&str, Change, bool); 4] = [
        ("full run", |_| (), true),
        ("short thread", |c| c.message_count = 9_999, false),
        (
            "unknown display",
            |c| c.display_refresh_interval_ms = None,
            false,
        ),
        (
            "raised stall threshold",
            |c| c.config.stall_threshold_ms = 1_000.0,
            false,
        ),
    ];

    for (run, change_run, run_counts) in runs {
        for (keys, change_keys, keys_verdict, keys_checks) in keystroke_states {
            for (scroll, change_scroll, one_page, continuous) in scroll_states {
                let case = format!("{run} / keystrokes: {keys} / scroll: {scroll}");
                let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
                change_run(&mut capture);
                for change in change_keys.iter().chain(change_scroll) {
                    change(&mut capture);
                }
                let text_is_wrong = !capture.characters_in_order;
                let report = evaluate_native_latency_capture(
                    capture,
                    None,
                    None,
                    None,
                    None,
                    DesktopBudgets::default(),
                );

                let (keystrokes, one_page, continuous) = if run_counts {
                    ((keys_verdict, keys_checks), one_page, continuous)
                } else {
                    let keystrokes = if text_is_wrong {
                        (Fail, [None, NO, None])
                    } else {
                        (Incomplete, [None; 3])
                    };
                    (keystrokes, (Incomplete, None), (Incomplete, [None; 3]))
                };
                let verdicts = [keystrokes.0, one_page.0, continuous.0];
                let overall = if verdicts.contains(&Fail) {
                    Fail
                } else if verdicts.contains(&Incomplete) {
                    Incomplete
                } else {
                    Pass
                };

                let ev = &report.evaluation;
                assert_eq!(
                    (
                        ev.keystroke_verdict,
                        [
                            ev.keystroke_present_within_budget,
                            ev.keystroke_ordered,
                            ev.keystroke_all_correlated,
                        ]
                    ),
                    keystrokes,
                    "{case}: {ev:?}"
                );
                assert_eq!(
                    (
                        ev.discrete_scroll_verdict,
                        ev.discrete_scroll_all_correlated
                    ),
                    one_page,
                    "{case}: {ev:?}"
                );
                assert_eq!(
                    (
                        ev.continuous_scroll_verdict,
                        [
                            ev.continuous_scroll_p50_within_budget,
                            ev.continuous_scroll_p95_within_budget,
                            ev.continuous_scroll_zero_active_stalls,
                        ]
                    ),
                    continuous,
                    "{case}: {ev:?}"
                );
                assert_eq!(ev.verdict, overall, "{case}: {ev:?}");
                assert_eq!(ev.passed, overall == Pass, "{case}");
                assert_eq!(ev.failure_reasons.is_empty(), overall != Fail, "{case}");
                assert_eq!(
                    ev.incomplete_reasons.is_empty(),
                    !verdicts.contains(&Incomplete)
                        && !keys.contains("fallback")
                        && !keys.contains("tick")
                        && !scroll.contains("fallback")
                        && !scroll.contains("motionless"),
                    "{case}: {ev:?}"
                );

                // The text report agrees with the JSON.
                let md = format_native_latency_markdown(&report);
                let status = |label: &str| {
                    md.lines()
                        .find(|line| line.starts_with(&format!("| **{label}")))
                        .and_then(|line| line.rsplit("**").nth(1))
                        .expect("report row")
                };
                assert_eq!(
                    status("Keystroke -> Frame Presented**"),
                    keystrokes.0.label(),
                    "{case}"
                );
                assert_eq!(
                    status("Discrete 1-Page Scroll -> Frame Presented**"),
                    match one_page.0 {
                        Pass => "INFO",
                        other => other.label(),
                    },
                    "{case}"
                );
                assert_eq!(
                    status("Continuous Scroll Frame Interval"),
                    continuous.0.label(),
                    "{case}"
                );
                let order = match keystrokes.1[1] {
                    Some(true) => "YES",
                    Some(false) => "NO",
                    None => "NOT PROVEN",
                };
                assert!(
                    md.contains(&format!("- **Keystrokes in order:** {order} (")),
                    "{case}"
                );
            }
        }
    }
}

#[test]
fn a_run_with_a_changed_limit_is_not_a_budget_run() {
    type Change = fn(&mut NativeLatencyBenchConfig, &mut DesktopBudgets);
    let changes: [(&str, Change); 7] = [
        ("stall threshold", |c, _| c.stall_threshold_ms = 1_000.0),
        ("stall threshold", |c, _| c.stall_threshold_ms = 5.0),
        ("frames to wait", |c, _| c.max_wait_frames_per_input = 600),
        ("scroll distance", |c, _| {
            c.continuous_scroll_px_per_frame = 1.0
        }),
        ("keystroke p95 budget", |_, b| {
            b.keystroke_to_glyph_p95_ms = 50.0
        }),
        ("scroll p50 budget", |_, b| b.scroll_frame_p50_ms = 16.6),
        ("scroll p95 budget", |_, b| b.scroll_frame_p95_ms = 50.0),
    ];
    for (name, change) in changes {
        for (keystroke_ms, interval_ms) in [(7.0, 8.333), (60.0, 60.0)] {
            let mut capture = sample_capture(&[keystroke_ms; 20], &[interval_ms; 120], true);
            let mut budgets = DesktopBudgets::default();
            change(&mut capture.config, &mut budgets);
            let evaluation =
                evaluate_native_latency_capture(capture, None, None, None, None, budgets)
                    .evaluation;
            assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
            assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
            assert!(
                evaluation.incomplete_reasons[0].starts_with(&format!("not a budget run: {name}")),
                "{evaluation:?}"
            );
        }
    }
}

#[test]
fn capture_of_another_format_version_is_refused_with_the_reason() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("capture.json");
    let load_error = |json: &serde_json::Value| {
        fs::write(&path, json.to_string()).expect("write");
        let err = load_and_evaluate_capture_file(&path, DesktopBudgets::default())
            .expect_err("capture must be refused");
        format!("{err:#}")
    };
    let current =
        serde_json::to_value(sample_capture(&[7.0; 20], &[8.333; 120], true)).expect("serialize");

    // Version 2 had no capture time.
    let mut older = current.clone();
    older["schema_version"] = 2.into();
    older
        .as_object_mut()
        .expect("object")
        .remove("captured_at_utc");
    let message = load_error(&older);
    assert!(message.contains("made by an older version"), "{message}");
    assert!(message.contains("capture format 2"), "{message}");
    assert!(message.contains("record it again"), "{message}");
    assert!(!message.contains("missing field"), "{message}");

    // The same fields do not make another version readable.
    let mut newer = current;
    newer["schema_version"] = (NATIVE_LATENCY_SCHEMA_VERSION + 1).into();
    let message = load_error(&newer);
    assert!(message.contains("made by a newer version"), "{message}");
}

#[test]
fn frames_held_back_by_the_system_do_not_blame_the_app() {
    for limit in [
        SystemFrameLimit::WindowInactive,
        SystemFrameLimit::LowPowerMode,
        SystemFrameLimit::ThermalPressure,
    ] {
        for (keystroke_ms, interval_ms) in [(40.0, 33.3), (7.0, 8.333)] {
            let mut capture = sample_capture(&[keystroke_ms; 20], &[interval_ms; 120], true);
            capture.system_frame_limits = vec![limit];
            let evaluation = evaluate(capture);
            assert_eq!(evaluation.verdict, NativeLatencyVerdict::Incomplete);
            assert!(evaluation.failure_reasons.is_empty(), "{evaluation:?}");
        }
    }
}

#[test]
fn report_names_the_real_message_count_and_explains_the_median_limit() {
    let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
    capture.message_count = 60;
    let report =
        evaluate_native_latency_capture(capture, None, None, None, None, DesktopBudgets::default());
    let md = format_native_latency_markdown(&report);
    assert!(
        md.contains("| **Continuous Scroll Frame Interval, 60 Messages (Active Only)** | 120 |")
    );
    assert!(!md.contains("10k"), "{md}");
    assert!(md.contains("| **INCOMPLETE** |"));
    assert!(md.contains("checked against 8.50 ms, not 8.3 ms"));
    assert!(md.contains(SCROLL_P50_LIMIT_EXPLANATION));
}

#[test]
fn offline_report_describes_the_capture_and_not_the_evaluating_host() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("capture.json");
    let mut capture = sample_capture(&[7.0; 20], &[8.333; 120], true);
    // Values that no evaluating host can have.
    capture.platform = "other-os".to_owned();
    capture.arch = "other-arch".to_owned();
    fs::write(&path, serde_json::to_vec(&capture).expect("serialize")).expect("write");

    let report =
        load_and_evaluate_capture_file(&path, DesktopBudgets::default()).expect("evaluate capture");
    assert!(report.evaluation.passed);
    assert_eq!(report.hardware, None);
    assert_eq!(report.software_rasterizer, None);
    assert_eq!(report.seed, None);

    let md = format_native_latency_markdown(&report);
    assert!(md.contains("| Captured At (UTC) | `2026-01-02T03:04:05Z` |"));
    assert!(md.contains("| Operating System | `other-os` |"));
    assert!(md.contains("| Architecture | `other-arch` |"));
    assert!(md.contains("| CPU, RAM & Graphics | unknown"));
    assert!(!md.contains(&HardwareInfo::detect().cpu_model));
}

#[test]
fn staged_database_has_no_enabled_mcp_server() {
    let dir = TempDir::new().expect("tempdir");
    let source = dir.path().join("chats.db");
    seed_sqlite_database(SeedConfig::custom(1, 2, 2), &source).expect("seed source");
    let enabled = |path: &Path| -> Vec<bool> {
        let db = rusqlite::Connection::open(path).expect("open");
        let mut rows = db
            .prepare("SELECT enabled FROM mcp_servers")
            .expect("prepare");
        rows.query_map([], |row| row.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    };
    rusqlite::Connection::open(&source)
        .and_then(|db| {
            db.execute(
                "INSERT INTO mcp_servers (id, name, transport_json) VALUES ('a', 'a', '{}')",
                [],
            )
        })
        .expect("insert server");

    let profile = dir.path().join("profile");
    fs::create_dir_all(&profile).expect("profile dir");
    let config = NativeLatencyHarnessConfig {
        db_path: Some(source.clone()),
        ..NativeLatencyHarnessConfig::default()
    };
    let staged = stage_database(&config, &profile).expect("stage database");
    assert_eq!(enabled(&staged), [false]);
    assert_eq!(enabled(&source), [true], "the original must stay as it is");
}

#[test]
fn seeded_thread_keeps_every_message_on_the_active_path() {
    for seed in 1..=20 {
        let config = NativeLatencyHarnessConfig {
            seed,
            messages: 200,
            per_chat: 200,
            ..NativeLatencyHarnessConfig::default()
        };
        let corpus = crate::seed::generate_corpus(native_latency_seed_config(&config))
            .expect("generate corpus");
        for conversation in corpus.conversations {
            let tree = conversation.into_tree().expect("conversation tree");
            assert_eq!(
                tree.conversation()
                    .active_leaf
                    .map_or(0, |leaf| tree.active_path(leaf).len()),
                200,
                "seed {seed}"
            );
        }
    }
}

#[test]
fn staged_database_keeps_messages_that_are_only_in_the_wal() {
    let dir = TempDir::new().expect("tempdir");
    let source = dir.path().join("open.db");
    let writer = rusqlite::Connection::open(&source).expect("open source");
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE t (x); INSERT INTO t VALUES (1), (2);",
        )
        .expect("write to WAL");

    let profile = dir.path().join("profile");
    fs::create_dir_all(&profile).expect("profile dir");
    let config = NativeLatencyHarnessConfig {
        db_path: Some(source),
        ..NativeLatencyHarnessConfig::default()
    };
    let staged = stage_database(&config, &profile).expect("stage database");
    let rows: i64 = rusqlite::Connection::open(staged)
        .and_then(|db| db.query_row("SELECT COUNT(*) FROM t", [], |row| row.get(0)))
        .expect("read staged copy");
    assert_eq!(rows, 2);
}

#[test]
fn evaluate_capture_flags_out_of_order_keystrokes() {
    let capture = sample_capture(&[5.0, 6.0, 7.0], &[8.2, 8.2, 8.2], false);
    let report = evaluate_native_latency_capture(
        capture,
        Some(HardwareInfo::detect()),
        Some("target/release/shale".to_owned()),
        Some(DEFAULT_SEED),
        None,
        DesktopBudgets::default(),
    );
    assert!(!report.evaluation.passed);
    assert_eq!(report.evaluation.keystroke_ordered, Some(false));
    assert!(
        report
            .evaluation
            .failure_reasons
            .iter()
            .any(|r| r.contains("out of order"))
    );
}
