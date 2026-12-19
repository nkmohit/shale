//! CSV and Markdown report formatting for cross-application comparison results.

use std::fmt::Write as _;

use crate::seed::SeedPreset;
use crate::stats::csv_escape;

use super::{COMPARE_CSV_HEADER, CompareReport, CompareRunMode, PhaseComparisonStats};

/// Formats raw per-run comparison rows using the exact 13-column [`COMPARE_CSV_HEADER`] schema.
#[must_use]
pub fn format_compare_csv(report: &CompareReport) -> String {
    let mut csv = String::with_capacity(256 + report.rows.len() * 180);
    csv.push_str(COMPARE_CSV_HEADER);
    csv.push('\n');

    for r in &report.rows {
        let startup_str = r
            .startup_ms
            .map_or_else(String::new, |ms| format!("{ms:.3}"));
        let pss_str = r.tree_pss_kb.map_or_else(String::new, |v| v.to_string());
        let cols = [
            csv_escape(&r.timestamp_utc),
            csv_escape(&r.os),
            csv_escape(&r.arch),
            csv_escape(&r.cpu),
            csv_escape(&r.gpu),
            csv_escape(&r.app),
            csv_escape(&r.version),
            r.run_index.to_string(),
            startup_str,
            r.tree_rss_kb.to_string(),
            pss_str,
            r.process_count.to_string(),
            csv_escape(&r.notes),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }

    csv
}

/// Formats a mandatory hardware disclosure header, seeded dataset & cache-drop disclosure,
/// side-by-side cold/warm median/p95 comparison summary, and Electron import guide in Markdown.
#[must_use]
pub fn format_compare_markdown(report: &CompareReport) -> String {
    let hw = &report.hardware;
    let mut md = String::with_capacity(3072);

    md.push_str("# Cross-Application Desktop Benchmark Comparison\n\n");
    md.push_str("## Hardware & Methodology Disclosure\n\n");
    let _ = writeln!(md, "- **Timestamp (UTC)**: `{}`", hw.timestamp_utc);
    let _ = writeln!(md, "- **OS / Kernel**: {} (`{}`)", hw.os, hw.kernel);
    let _ = writeln!(md, "- **Architecture**: `{}`", hw.arch);
    let _ = writeln!(md, "- **CPU**: {}", hw.cpu_summary());
    let _ = writeln!(md, "- **System RAM**: {} MiB", hw.total_ram_mb);
    let _ = writeln!(md, "- **Graphics / Display**: {}", hw.gpu_and_display);
    let _ = writeln!(md, "- **Run Mode**: `{}`", report.mode.as_str());
    let _ = writeln!(md, "- **Seeded Dataset**: `{}`", report.dataset_label);
    let _ = writeln!(
        md,
        "- **OS Page-Cache Drop (`{}`)**: {}\n",
        report.cache_drop_policy.as_str(),
        report.cache_drop_note
    );

    if !report.summaries.is_empty() {
        md.push_str("### Measured Binaries\n\n");
        for s in &report.summaries {
            let _ = writeln!(
                md,
                "- **`{}`** (`{}`): `{}` ({:.2} MB) — dataset: {}",
                s.info.name,
                s.info.version,
                s.info.binary_path.display(),
                (s.info.binary_size_bytes as f64) / 1_000_000.0,
                s.dataset_status.summary_label()
            );
        }
        md.push('\n');

        if report.mode == CompareRunMode::Both {
            md.push_str("## Side-by-Side Cold vs Warm Summary (`p50` Median / `p95`)\n\n");
            md.push_str("| Application | Dataset | Runs (Cold/Warm) | Cold Startup p50 / p95 (ms) | Warm Startup p50 / p95 (ms) | Cold RSS p50 (MiB) | Warm RSS p50 (MiB) | Tree PSS p50 (MiB) | Processes (p50) |\n");
            md.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");

            for s in &report.summaries {
                let cold_runs = s.cold.as_ref().map_or(0, |c| c.runs);
                let warm_runs = s.warm.as_ref().map_or(0, |w| w.runs);
                let cold_startup = format_phase_startup_pair(s.cold.as_ref());
                let warm_startup = format_phase_startup_pair(s.warm.as_ref());
                let cold_rss = s.cold.as_ref().map_or_else(
                    || "n/a".to_owned(),
                    |c| format!("{:.2}", c.tree_rss_kb.p50 / 1_024.0),
                );
                let warm_rss = s.warm.as_ref().map_or_else(
                    || "n/a".to_owned(),
                    |w| format!("{:.2}", w.tree_rss_kb.p50 / 1_024.0),
                );
                let pss_col = s
                    .tree_pss_kb
                    .map_or_else(|| "n/a".to_owned(), |p| format!("{:.2}", p.p50 / 1_024.0));
                let _ = writeln!(
                    md,
                    "| **{}** | {} | {}/{} | {} | {} | {} | {} | {} | {:.0} |",
                    s.info.name,
                    s.dataset_status.summary_label(),
                    cold_runs,
                    warm_runs,
                    cold_startup,
                    warm_startup,
                    cold_rss,
                    warm_rss,
                    pss_col,
                    s.process_count.p50
                );
            }
        } else {
            let phase_label = report.mode.as_str();
            let _ = writeln!(
                md,
                "## Summary — `{phase_label}` (`p50` Median / `p95` / `Min`–`Max`)\n"
            );
            md.push_str("| Application | Dataset | Runs | Startup p50 (ms) | Startup p95 (ms) | Tree RSS p50 (MiB) | Tree RSS p95 (MiB) | Tree PSS p50 (MiB) | Processes (p50) |\n");
            md.push_str("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");

            for s in &report.summaries {
                let (startup_p50_col, startup_p95_col) = match s.startup_ms {
                    Some(st) => (format!("{:.2}", st.p50), format!("{:.2}", st.p95)),
                    None => ("unverified".to_owned(), "unverified".to_owned()),
                };
                let rss_p50_mib = s.tree_rss_kb.p50 / 1_024.0;
                let rss_p95_mib = s.tree_rss_kb.p95 / 1_024.0;
                let pss_col = s
                    .tree_pss_kb
                    .map_or_else(|| "n/a".to_owned(), |p| format!("{:.2}", p.p50 / 1_024.0));
                let _ = writeln!(
                    md,
                    "| **{}** | {} | {} | {} | {} | {:.2} | {:.2} | {} | {:.0} |",
                    s.info.name,
                    s.dataset_status.summary_label(),
                    s.runs,
                    startup_p50_col,
                    startup_p95_col,
                    rss_p50_mib,
                    rss_p95_mib,
                    pss_col,
                    s.process_count.p50
                );
            }
        }
    }

    if report.dataset_messages.is_some() || report.dataset_label != "none (empty profile)" {
        let (preset_flag, chatgpt_export_file) = infer_seed_preset_and_export_file(report);
        md.push_str("\n### Seeded Dataset & Electron App Import Protocol\n\n");
        md.push_str("- **Shale**: Receives a fresh copy of the seeded SQLite WAL+FTS5 database automatically via `--db <profile>/data/shale.db`.\n");
        md.push_str("- **Cherry Studio / Chatbox (Electron)**: To benchmark on the identical imported dataset rather than staged JSON exports, run a one-time export & GUI import into reusable profile directories:\n");
        let _ = writeln!(
            md,
            "  1. `shale-bench seed --preset {preset_flag} --out-dir ./bench-seed`"
        );
        let _ = writeln!(
            md,
            "  2. Launch Cherry Studio with `--user-data-dir=./profiles/cherry-studio` and import `./bench-seed/{chatgpt_export_file}`, then quit cleanly."
        );
        let _ = writeln!(
            md,
            "  3. Launch Chatbox with `--user-data-dir=./profiles/chatbox` and import `./bench-seed/{chatgpt_export_file}`, then quit cleanly."
        );
        md.push_str("  4. Re-run `shale-bench compare --dataset ./bench-seed --profile cherry-studio=./profiles/cherry-studio --profile chatbox=./profiles/chatbox --mode both --runs 20`.\n");
    }

    if !report.skipped_apps.is_empty() {
        md.push_str("\n### Unmeasured / Missing Targets on This Host\n\n");
        for (name, reason) in &report.skipped_apps {
            let _ = writeln!(md, "- **`{name}`**: {reason}");
        }
    }

    md
}

fn infer_seed_preset_and_export_file(report: &CompareReport) -> (&'static str, &'static str) {
    let label = report.dataset_label.as_str();
    if label.starts_with("seed_1k ")
        || label == "seed_1k"
        || report.dataset_messages == Some(SeedPreset::OneK.total_messages())
    {
        ("1k", "chatgpt_seed_1k.json")
    } else if label.starts_with("seed_100k ")
        || label == "seed_100k"
        || report.dataset_messages == Some(SeedPreset::HundredK.total_messages())
    {
        ("100k", "chatgpt_seed_100k.json")
    } else {
        ("10k", "chatgpt_seed_10k.json")
    }
}

fn format_phase_startup_pair(phase: Option<&PhaseComparisonStats>) -> String {
    match phase.and_then(|p| p.startup_ms) {
        Some(st) => format!("{:.2} / {:.2}", st.p50, st.p95),
        None => "unverified".to_owned(),
    }
}
