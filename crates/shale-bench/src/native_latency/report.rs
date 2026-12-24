//! Writes the results as JSON and Markdown.

use std::fmt::Write as _;

use anyhow::{Context, Result};

use crate::stats::SummaryStats;

use super::{
    MIN_CONTINUOUS_SCROLL_FRAMES, MIN_DISCRETE_SCROLL_SAMPLES, MIN_KEYSTROKE_SAMPLES,
    MIN_THREAD_MESSAGES, NativeLatencyReport, NativeLatencyVerdict, SCROLL_P50_LIMIT_EXPLANATION,
    SLOW_RUN_FAILS_EXPLANATION,
};

/// Formats a [`NativeLatencyReport`] as pretty-printed JSON.
pub fn format_native_latency_json(report: &NativeLatencyReport) -> Result<String> {
    let mut json = serde_json::to_string_pretty(report)
        .context("failed serializing NativeLatencyReport to JSON")?;
    json.push('\n');
    Ok(json)
}

/// Formats a [`NativeLatencyReport`] as an honest, publication-grade Markdown report
/// keeping CPU-only measurements strictly separate from native frame-presentation timings.
#[must_use]
pub fn format_native_latency_markdown(report: &NativeLatencyReport) -> String {
    let cap = &report.capture;
    let m = &report.metrics;
    let ev = &report.evaluation;

    let mut md = String::with_capacity(4096);
    md.push_str("# Shale Native Keystroke & Scroll Presentation Latency Report\n\n");
    if report.software_rasterizer == Some(true) {
        md.push_str(
            "> **Environment Notice:** Captured under a **software rasterizer** (`Xvfb`/Lavapipe). Presentation timings reflect software rendering rather than hardware Metal/Vulkan/DirectX GPUs.\n\n",
        );
    }

    md.push_str("## Host, Display & Instrumentation Disclosure\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Captured At (UTC) | `{}` |", cap.captured_at_utc);
    if let Some(hw) = &report.hardware {
        let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
        let _ = writeln!(md, "| Architecture | `{}` |", cap.arch);
        let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
        let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
        let _ = writeln!(md, "| Graphics / Display | {} |", hw.gpu_and_display);
    } else {
        let _ = writeln!(md, "| Operating System | `{}` |", cap.platform);
        let _ = writeln!(md, "| Architecture | `{}` |", cap.arch);
        md.push_str(
            "| CPU, RAM & Graphics | unknown (evaluated offline, the capture does not record them) |\n",
        );
    }
    let _ = writeln!(md, "| Build Profile | `{}` |", cap.build_profile);
    if let Some(binary_path) = &report.binary_path {
        let _ = writeln!(md, "| Target Binary | `{binary_path}` |");
    }
    let _ = writeln!(md, "| Active Thread Messages | {} |", cap.message_count);
    let _ = writeln!(
        md,
        "| Viewport | {:.0}×{:.0} px |",
        cap.viewport_width_px, cap.viewport_height_px
    );
    match (cap.display_refresh_hz, cap.display_refresh_interval_ms) {
        (Some(hz), Some(ms)) => {
            let _ = writeln!(md, "| Display Refresh | {hz:.1} Hz ({ms:.2} ms/frame) |");
        }
        _ => {
            md.push_str(
                "| Display Refresh | unavailable (using 12.5 ms dropped-frame fallback) |\n",
            );
        }
    }
    let _ = writeln!(md, "| Clock Domain | `{}` |", cap.clock_domain);
    let _ = writeln!(
        md,
        "| Presentation Boundary | `{}` |",
        cap.present_boundary_method
    );
    let _ = writeln!(
        md,
        "| Dispatch Paths | keystroke=`{}`, scroll=`{}` |",
        cap.keystroke_dispatch_mode, cap.scroll_dispatch_mode
    );
    if let Some(cold_ms) = report.cold_start_first_frame_ms {
        let _ = writeln!(
            md,
            "| First-Frame Readiness (`SHALE_BENCH_READY_FILE`) | {cold_ms:.2} ms |"
        );
    }
    let _ = writeln!(
        md,
        "| Overall Hardware Target Verdict | **{}** |\n",
        ev.verdict.label()
    );

    md.push_str("## 1. Native Frame-Presentation Latency (Same Clock Domain)\n\n");
    md.push_str(
        "Each input is correlated with the **first frame visibly painting its change**, ignoring unrelated paints. Latency ends when `present()` has submitted that frame; GPU completion and scan-out follow and are not included. Discrete inputs and uninterrupted continuous scrolling are measured separately.\n\n",
    );
    md.push_str("| Metric | Samples | Hardware Target | p50 | p95 | p99 | Max | Status |\n");
    md.push_str("| --- | ---: | --- | ---: | ---: | ---: | ---: | :---: |\n");

    write_stats_row(
        &mut md,
        "Keystroke -> Frame Presented",
        m.keystroke_input_to_present_ms,
        &format!("p95 <= {:.1} ms", ev.keystroke_p95_budget_ms),
        ev.keystroke_verdict.label(),
    );
    write_stats_row(
        &mut md,
        "Keystroke -> Frame Presented, Without Display Wait",
        m.keystroke_app_latency_ms,
        "app share of the latency",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Keystroke Wait For Display Refresh",
        m.keystroke_display_wait_ms,
        "display share, up to one refresh interval",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Keystroke -> First Correlated Paint Commit",
        m.keystroke_input_to_paint_ms,
        "diagnostic (pre-present)",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> Frame Presented",
        m.discrete_scroll_input_to_present_ms,
        "discrete diagnostic (separate from continuous)",
        if ev.discrete_scroll_verdict == NativeLatencyVerdict::Pass {
            "INFO"
        } else {
            ev.discrete_scroll_verdict.label()
        },
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> Frame Presented, Without Display Wait",
        m.discrete_scroll_app_latency_ms,
        "app share of the latency",
        "INFO",
    );
    write_stats_row(
        &mut md,
        "Discrete 1-Page Scroll -> First Correlated Paint Commit",
        m.discrete_scroll_input_to_paint_ms,
        "diagnostic (pre-present)",
        "INFO",
    );
    write_stats_row(
        &mut md,
        &format!(
            "Continuous Scroll Frame Interval, {} Messages (Active Only)",
            cap.message_count
        ),
        m.continuous_scroll_frame_interval_ms,
        &format!(
            "p50 <= {:.1} ms (limit {:.2} ms) & p95 <= {:.1} ms",
            ev.scroll_p50_budget_ms, ev.scroll_p50_limit_ms, ev.scroll_p95_budget_ms
        ),
        ev.continuous_scroll_verdict.label(),
    );

    let _ = writeln!(
        md,
        "\nThe scroll median is checked against {:.2} ms, not {:.1} ms: {}",
        ev.scroll_p50_limit_ms, ev.scroll_p50_budget_ms, SCROLL_P50_LIMIT_EXPLANATION
    );
    let _ = writeln!(
        md,
        "\nBelow {MIN_THREAD_MESSAGES} messages or with a changed limit the whole run is `INCOMPLETE`. Fewer than {MIN_KEYSTROKE_SAMPLES} keystrokes, {MIN_DISCRETE_SCROLL_SAMPLES} one-page scrolls or {MIN_CONTINUOUS_SCROLL_FRAMES} scroll frames make only that part `INCOMPLETE`; another part can still be a `FAIL`. {SLOW_RUN_FAILS_EXPLANATION} Only typed text that comes out wrong is a `FAIL` in every run."
    );

    md.push_str("\n### Correlation & Verification Checks\n\n");
    let _ = writeln!(
        md,
        "- **Keystrokes in order:** {} (`{}` expected, `{}` observed; {}/{} correlated; {} unrelated frame(s) skipped)",
        match ev.keystroke_ordered {
            Some(true) => "YES",
            Some(false) => "NO",
            None => "NOT PROVEN",
        },
        cap.expected_typed_text.len(),
        cap.observed_typed_text.len(),
        m.keystroke_correlated,
        m.keystroke_total,
        m.keystroke_skipped_unrelated_frames
    );
    let _ = writeln!(
        md,
        "- **Discrete one-page scrolls:** {}/{} correlated{} ({} unrelated frame(s) skipped)",
        m.discrete_scroll_correlated,
        m.discrete_scroll_total,
        if ev.discrete_scroll_verdict == NativeLatencyVerdict::Incomplete {
            ", which proves nothing in this run"
        } else {
            ""
        },
        m.discrete_scroll_skipped_unrelated_frames
    );
    let fps_str = m
        .continuous_scroll_effective_fps_p50
        .map_or_else(|| "n/a".to_owned(), |fps| format!("{fps:.1} Hz median"));
    let _ = writeln!(
        md,
        "- **Uninterrupted continuous scroll:** {} consecutive active frames (zero idle gaps), {} visible scroll position changes, effective pace {fps_str}, {} active stall(s) > {:.1} ms, {} estimated dropped frame(s) > {:.2} ms\n",
        cap.continuous_scroll.frames_driven,
        m.continuous_scroll_position_changes,
        m.continuous_scroll_stalls_over_threshold,
        cap.continuous_scroll.stall_threshold_ms,
        m.continuous_scroll_estimated_dropped_frames,
        cap.continuous_scroll.dropped_frame_threshold_ms
    );

    md.push_str("## 2. CPU-Only Timing Breakdown (Strictly Separate from Presentation)\n\n");
    md.push_str("| CPU-Only Metric | Samples | p50 | p95 | p99 | Max |\n");
    md.push_str("| --- | ---: | ---: | ---: | ---: | ---: |\n");
    write_cpu_row(
        &mut md,
        "Keystroke Synchronous Dispatch CPU",
        m.keystroke_cpu_dispatch_ms,
    );
    write_cpu_row(
        &mut md,
        "Keystroke Correlated Frame Render+Paint CPU",
        m.keystroke_frame_cpu_ms,
    );
    write_cpu_row(
        &mut md,
        "Discrete Scroll Synchronous Dispatch CPU",
        m.discrete_scroll_cpu_dispatch_ms,
    );
    write_cpu_row(
        &mut md,
        "Discrete Scroll Correlated Frame Render+Paint CPU",
        m.discrete_scroll_frame_cpu_ms,
    );
    write_cpu_row(
        &mut md,
        "Continuous Scroll Active Frame Render+Paint CPU",
        m.continuous_scroll_frame_cpu_ms,
    );

    md.push_str("\n## 3. Active Continuous-Scroll Stalls\n\n");
    if cap.continuous_scroll.active_stalls.is_empty() {
        let _ = writeln!(
            md,
            "No active stalls exceeding {:.1} ms detected across {} uninterrupted frames{}.\n",
            cap.continuous_scroll.stall_threshold_ms,
            cap.continuous_scroll.frames_driven,
            if ev.continuous_scroll_zero_active_stalls == Some(true) {
                ""
            } else {
                ", which proves nothing in this run"
            }
        );
    } else {
        let _ = writeln!(
            md,
            "Recorded {} stall(s) (showing up to {} entries) exceeding {:.1} ms during uninterrupted active scrolling:\n",
            cap.continuous_scroll.stalls_over_threshold,
            cap.continuous_scroll.active_stalls.len(),
            cap.continuous_scroll.stall_threshold_ms
        );
        md.push_str("| Active Frame # | Presentation Interval (ms) | CPU Render+Paint (ms) | Scroll Top Item # |\n");
        md.push_str("| ---: | ---: | ---: | ---: |\n");
        for stall in &cap.continuous_scroll.active_stalls {
            let _ = writeln!(
                md,
                "| {} | {:.3} | {:.3} | {} |",
                stall.frame_index, stall.interval_ms, stall.frame_cpu_ms, stall.scroll_top_item_ix
            );
        }
        md.push('\n');
    }

    if !ev.failure_reasons.is_empty() {
        md.push_str("## Budget Findings\n\n");
        for reason in &ev.failure_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    if !ev.incomplete_reasons.is_empty() {
        md.push_str("## Not Proven By This Run\n\n");
        for reason in &ev.incomplete_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    md
}

fn write_stats_row(
    md: &mut String,
    label: &str,
    stats: Option<SummaryStats>,
    budget: &str,
    status: &str,
) {
    match stats {
        Some(s) => {
            let _ = writeln!(
                md,
                "| **{label}** | {} | `{budget}` | {:.3} ms | {:.3} ms | {:.3} ms | {:.3} ms | **{status}** |",
                s.count, s.p50, s.p95, s.p99, s.max
            );
        }
        None => {
            let _ = writeln!(
                md,
                "| **{label}** | 0 | `{budget}` | — | — | — | — | **{status}** |"
            );
        }
    }
}

fn write_cpu_row(md: &mut String, label: &str, stats: Option<SummaryStats>) {
    match stats {
        Some(s) => {
            let _ = writeln!(
                md,
                "| {label} | {} | {:.3} ms | {:.3} ms | {:.3} ms | {:.3} ms |",
                s.count, s.p50, s.p95, s.p99, s.max
            );
        }
        None => {
            let _ = writeln!(md, "| {label} | 0 | — | — | — | — |");
        }
    }
}
