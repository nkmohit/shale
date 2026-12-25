//! Writes the results as Markdown and CSV.

use std::fmt::Write as _;

use crate::budgets::{GateMeasurement, GateStatus};
use crate::stats::{SummaryStats, csv_escape};

use super::CiSuiteReport;

// ============================================================================
// Publication-Grade Markdown (`BENCHMARKS.md`) & CSV Formatters
// ============================================================================

/// Keeps multi-line gate notes (such as app output) inside one Markdown table cell.
pub(super) fn markdown_table_cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace("\r\n", "<br>")
        .replace(['\r', '\n'], "<br>")
}

pub(super) const GATE_COLD_START_ID: &str = "gate9a_cold_start_first_frame";
pub(super) const GATE_IDLE_RSS_ID: &str = "gate9b_idle_rss";
pub(super) const GATE_IDLE_CPU_ID: &str = "gate9c_idle_cpu";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppGateOutcome {
    /// Gate was absent or skipped.
    Skipped,
    /// Gate failed before producing any measured samples (`stats.is_none()`).
    FailedUnmeasured,
    /// Gate recorded partial samples and failed due to missed readiness or early exit.
    FailedIncomplete,
    /// Gate completed all runs and passed or failed its budget (`stats.is_some()`).
    Measured(GateStatus),
}

fn find_gate<'a>(report: &'a CiSuiteReport, gate_id: &str) -> Option<&'a GateMeasurement> {
    report.gates.iter().find(|g| g.gate_id == gate_id)
}

fn is_incomplete_app_gate_notes(notes: &str) -> bool {
    let lower = notes.to_ascii_lowercase();
    lower.contains("incomplete") || lower.contains("missed shale_bench_ready_file")
}

fn classify_app_gate(gate: Option<&GateMeasurement>) -> AppGateOutcome {
    let Some(g) = gate else {
        return AppGateOutcome::Skipped;
    };
    match (g.status, g.stats) {
        (GateStatus::Skipped, _) | (GateStatus::Pass, None) => AppGateOutcome::Skipped,
        (GateStatus::Fail, None) => AppGateOutcome::FailedUnmeasured,
        (GateStatus::Fail, Some(_)) if is_incomplete_app_gate_notes(&g.notes) => {
            AppGateOutcome::FailedIncomplete
        }
        (status, Some(_)) => AppGateOutcome::Measured(status),
    }
}

/// Purely determines whether the report's app runtime gates ran under a software rasterizer
/// (such as Xvfb/Lavapipe) rather than native GPU hardware, without reading host env vars.
fn report_uses_software_rasterizer(
    report: &CiSuiteReport,
    app_gates: &[Option<&GateMeasurement>],
) -> bool {
    for gate in app_gates.iter().flatten() {
        let lower = gate.notes.to_ascii_lowercase();
        if lower.contains("xvfb/lavapipe") || lower.contains("software vulkan") {
            return true;
        }
        if lower.contains("native hardware gpu") {
            return false;
        }
    }
    let lower = report.hardware.gpu_and_display.to_ascii_lowercase();
    lower.contains("lavapipe")
        || lower.contains("llvmpipe")
        || lower.contains("software vulkan")
        || lower.contains("swiftshader")
}

/// Extracts a measured `PSS p50 ... MiB` fragment from `gate9b_idle_rss.notes`, returning `None`
/// when PSS is unavailable (`PSS n/a`) or unmeasured.
fn extract_pss_summary(notes: &str) -> Option<&str> {
    let start = notes.find("PSS p50 ")?;
    let rest = &notes[start..];
    let end = rest.find([';', ')']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}

/// Explains why `gate9b_idle_rss` carries no PSS figure. Only an explicit `PSS n/a` note means the
/// host lacks PSS: incomplete runs omit PSS from their notes even when some samples had it.
fn missing_pss_reason(gate: Option<&GateMeasurement>) -> &'static str {
    match gate {
        None => "idle RSS gate did not run",
        Some(g) if g.status == GateStatus::Skipped => "idle RSS gate did not run",
        Some(g) if g.notes.contains("PSS n/a") => "unavailable on host",
        Some(_) => "not reported because idle RSS sampling was incomplete",
    }
}

/// Returns the measured PSS fragment, or an explicit unmeasured status with its reason.
fn format_pss_status(gate: &GateMeasurement) -> String {
    extract_pss_summary(&gate.notes).map_or_else(
        || format!("PSS not yet measured ({})", missing_pss_reason(Some(gate))),
        str::to_owned,
    )
}

fn sanitize_md_table_cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn format_gate_stat_pair(stats: SummaryStats, unit: &str) -> String {
    let sep = if unit == "%" { "" } else { " " };
    if stats.count == 1 {
        format!("p50 {:.2}{sep}{unit} (n=1)", stats.p50)
    } else {
        format!(
            "p50 {:.2}{sep}{unit}, p95 {:.2}{sep}{unit} (n={})",
            stats.p50, stats.p95, stats.count
        )
    }
}

fn format_app_gate_scope_entry(
    label: &str,
    gate: &GateMeasurement,
    outcome: AppGateOutcome,
) -> Option<String> {
    match outcome {
        AppGateOutcome::Skipped => None,
        AppGateOutcome::FailedUnmeasured => Some(format!(
            "{label} (`{}`: **FAIL**, unmeasured)",
            gate.gate_id
        )),
        AppGateOutcome::FailedIncomplete => {
            let stats = gate.stats?;
            let summary = format_gate_stat_pair(stats, &gate.unit);
            let pss = if gate.gate_id == GATE_IDLE_RSS_ID {
                format!(", {}", format_pss_status(gate))
            } else {
                String::new()
            };
            Some(format!(
                "{label} (`{}`: **FAIL** incomplete, {summary}{pss})",
                gate.gate_id
            ))
        }
        AppGateOutcome::Measured(status) => {
            let stats = gate.stats?;
            let summary = format_gate_stat_pair(stats, &gate.unit);
            let pss = if gate.gate_id == GATE_IDLE_RSS_ID {
                format!(", {}", format_pss_status(gate))
            } else {
                String::new()
            };
            Some(format!(
                "{label} (`{}`: **{status}**, {summary}{pss})",
                gate.gate_id
            ))
        }
    }
}

fn format_cold_start_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_COLD_START_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; `{GATE_COLD_START_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            format!(
                "**FAIL** (incomplete — {}; {summary}; cue: `SHALE_BENCH_READY_FILE`, `{GATE_COLD_START_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            if software_rasterizer {
                format!(
                    "**{status}** (software rasterizer CI ceiling; hardware GPU not yet measured): {summary}; cue: `SHALE_BENCH_READY_FILE` (`{GATE_COLD_START_ID}`)"
                )
            } else {
                format!(
                    "**{status}** (native hardware GPU): {summary}; cue: `SHALE_BENCH_READY_FILE` (`{GATE_COLD_START_ID}`)"
                )
            }
        }
    }
}

fn format_idle_rss_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_IDLE_RSS_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; PSS not yet measured, `{GATE_IDLE_RSS_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let pss = format_pss_status(g);
            format!(
                "**FAIL** (incomplete — {}; RSS {summary}; {pss}; `{GATE_IDLE_RSS_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let pss = format_pss_status(g);
            if software_rasterizer {
                format!(
                    "**{status}** (software rasterizer CI ceiling, empty window; hardware GPU not yet measured): RSS {summary}; {pss} (`{GATE_IDLE_RSS_ID}`)"
                )
            } else {
                format!(
                    "**{status}** (native hardware GPU, empty window): RSS {summary}; {pss} (`{GATE_IDLE_RSS_ID}`)"
                )
            }
        }
    }
}

/// Formats the idle CPU status cell. Unlike cold start and RSS, `gate9c_idle_cpu` is evaluated
/// against the CI budget even on native hardware, so the cell names that budget and reports the
/// stricter desktop target shown in the same row separately.
fn format_idle_cpu_section4_status(
    gate: Option<&GateMeasurement>,
    outcome: AppGateOutcome,
    software_rasterizer: bool,
    desktop_max_pct: f64,
) -> String {
    match (gate, outcome) {
        (None, _) => "Not yet measured".to_owned(),
        (Some(_), AppGateOutcome::Skipped) => {
            format!("Not yet measured (`{GATE_IDLE_CPU_ID}` skipped)")
        }
        (Some(g), AppGateOutcome::FailedUnmeasured) => format!(
            "**FAIL** (unmeasured — {}; `{GATE_IDLE_CPU_ID}`)",
            sanitize_md_table_cell(&g.notes)
        ),
        (Some(g), AppGateOutcome::FailedIncomplete) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            format!(
                "**FAIL** (incomplete — {}; {summary}; `{GATE_IDLE_CPU_ID}`)",
                sanitize_md_table_cell(&g.notes)
            )
        }
        (Some(g), AppGateOutcome::Measured(status)) => {
            let summary = g.stats.map_or_else(
                || "0 samples".to_owned(),
                |s| format_gate_stat_pair(s, &g.unit),
            );
            let env_label = if software_rasterizer {
                "software rasterizer CI"
            } else {
                "native hardware GPU"
            };
            let desktop_result = match g.stats {
                Some(stats) if !software_rasterizer => {
                    // The target is a maximum, so require p95 (not only the median) to be below it.
                    let verdict = if stats.p95 < desktop_max_pct {
                        "met"
                    } else {
                        "**not met**"
                    };
                    format!("{verdict} (p95 {:.2}%)", stats.p95)
                }
                _ => "not yet measured on hardware GPU".to_owned(),
            };
            format!(
                "**{status}** ({env_label}) against CI budget `{}`: {summary}; desktop target `< {desktop_max_pct:.1}%`: {desktop_result} (`{GATE_IDLE_CPU_ID}`)",
                g.budget_label
            )
        }
    }
}

/// Formats a [`CiSuiteReport`] as a complete, honest `BENCHMARKS.md` document.
#[must_use]
pub fn format_ci_markdown(report: &CiSuiteReport) -> String {
    let hw = &report.hardware;
    let mut md = String::with_capacity(4096);

    let gate9a = find_gate(report, GATE_COLD_START_ID);
    let gate9b = find_gate(report, GATE_IDLE_RSS_ID);
    let gate9c = find_gate(report, GATE_IDLE_CPU_ID);
    let app_gates = [gate9a, gate9b, gate9c];
    let software_rasterizer = report_uses_software_rasterizer(report, &app_gates);

    let outcome9a = classify_app_gate(gate9a);
    let outcome9b = classify_app_gate(gate9b);
    let outcome9c = classify_app_gate(gate9c);
    let app_gate_specs = [
        ("Cold Start to First Frame", gate9a, outcome9a),
        ("Idle Memory RSS (Empty Window)", gate9b, outcome9b),
        ("Idle CPU (Background)", gate9c, outcome9c),
    ];

    let any_app_measured = app_gate_specs.iter().any(|(_, _, outcome)| {
        matches!(
            outcome,
            AppGateOutcome::Measured(_) | AppGateOutcome::FailedIncomplete
        )
    });
    let any_app_enabled = app_gate_specs
        .iter()
        .any(|(_, _, outcome)| !matches!(outcome, AppGateOutcome::Skipped));

    let app_gate_entries: Vec<String> = app_gate_specs
        .iter()
        .filter_map(|(label, gate, outcome)| {
            gate.and_then(|g| format_app_gate_scope_entry(label, g, *outcome))
        })
        .collect();
    let skipped_app_ids: Vec<&str> = app_gate_specs
        .iter()
        .filter_map(|(_, gate, outcome)| {
            matches!(outcome, AppGateOutcome::Skipped)
                .then(|| gate.map(|g| g.gate_id.as_str()))
                .flatten()
        })
        .collect();

    md.push_str("# Shale Performance Benchmarks\n\n");
    md.push_str("All numbers below are real measurements captured directly by `shale-bench`.\n\n");

    if any_app_measured {
        let env_desc = if software_rasterizer {
            "under a software rasterizer (e.g., Xvfb/Lavapipe)"
        } else {
            "on native hardware GPU"
        };
        let _ = write!(
            md,
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), release binary size, and **real-binary app runtime gates executed {env_desc}**: {}. ",
            app_gate_entries.join("; ")
        );
        if !skipped_app_ids.is_empty() {
            let skipped_list = skipped_app_ids
                .iter()
                .map(|id| format!("`{id}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(
                md,
                "Skipped app runtime gates ({skipped_list}) remain **not yet measured**. "
            );
        }
        md.push_str(
            "Startup readiness uses the `SHALE_BENCH_READY_FILE` cue (GPUI next-frame callback; does not establish visible history hydration or display scanout), and `gate9b_idle_rss` measures an empty window rather than a loaded 50-chat workspace. ",
        );
        if software_rasterizer {
            md.push_str(
                "Native hardware-GPU cold start and empty-window RSS, loaded full-GUI working-set RAM (50 chats × 500 messages), hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or scanout), PSS when unavailable on the host, and third-party competitor baselines remain **not yet measured** and are tracked alongside measured app gates in Section 4.\n\n",
            );
        } else {
            md.push_str(
                "Loaded full-GUI working-set RAM (50 chats × 500 messages), hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or scanout), PSS when unavailable on the host, and third-party competitor baselines remain **not yet measured** and are tracked alongside measured app gates in Section 4.\n\n",
            );
        }
    } else if any_app_enabled {
        let _ = write!(
            md,
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), and release binary size captured on the host disclosed below. Real-binary app runtime gates were enabled but **failed without verified measurements**: {}. Live full-GUI cold start, empty-window and loaded full-GUI application RAM, hardware GPU scroll/token-to-pixel/glyph latency, PSS, and third-party competitor baselines remain **not yet measured** and are detailed in Section 4.\n\n",
            app_gate_entries.join("; ")
        );
    } else {
        md.push_str(
            "**Measurement Scope:** Section 1 reports **headless library and storage microbenchmarks**, headless GPUI CPU render/interaction proxies (`gate8a`–`gate8c`), and release binary size captured on the host disclosed below; real-binary app runtime gates (`gate9a`–`gate9c`) were skipped in this run. ",
        );
        md.push_str(
            "They do **not** measure live full-GUI cold start, empty-window or loaded full-GUI application RAM (GPUI runtime, fonts, text layout, GPU textures/buffers), ",
        );
        md.push_str(
            "hardware GPU scroll/token-to-pixel/glyph latency (dropped frames or display scanout), ",
        );
        md.push_str(
            "or third-party competitor baselines. Hardware-dependent GUI and cross-application metrics ",
        );
        md.push_str(
            "are listed separately in Section 4 as **not yet measured** until captured on real desktop GPU hardware.\n\n",
        );
    }

    md.push_str("## Host & Build Environment Disclosure\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Timestamp (UTC) | `{}` |", hw.timestamp_utc);
    let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
    let _ = writeln!(md, "| Architecture | `{}` |", hw.arch);
    let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
    let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
    let _ = writeln!(md, "| Graphics / Display | {} |", hw.gpu_and_display);
    let _ = writeln!(md, "| Rust Toolchain | `{}` |", hw.rustc_version);
    let _ = writeln!(md, "| Build Profile | `{}` |", hw.build_profile);
    let _ = writeln!(md, "| Deterministic Seed | `0x{:016X}` |\n", report.seed);
    md.push_str(
        "> Interpret all timings and memory figures strictly in the context of the host hardware and graphics environment disclosed above.\n\n",
    );

    if any_app_enabled {
        md.push_str("## 1. Deterministic CI & Real-Binary App Runtime Gates\n\n");
    } else {
        md.push_str(
            "## 1. Deterministic Headless CI Gates (Library & Storage Microbenchmarks)\n\n",
        );
    }
    md.push_str("| Gate | Workload | Budget | p50 | p95 | p99 | Max | Status | Notes |\n");
    md.push_str("| --- | --- | --- | ---: | ---: | ---: | ---: | :---: | --- |\n");

    for g in &report.gates {
        let (p50, p95, p99, max) = match g.stats {
            Some(s) if s.count == 1 => (
                format!("{:.2} {}", s.p50, g.unit),
                "—".to_owned(),
                "—".to_owned(),
                format!("{:.2} {}", s.max, g.unit),
            ),
            Some(s) => (
                format!("{:.3} {}", s.p50, g.unit),
                format!("{:.3} {}", s.p95, g.unit),
                format!("{:.3} {}", s.p99, g.unit),
                format!("{:.3} {}", s.max, g.unit),
            ),
            None => (
                "—".to_owned(),
                "—".to_owned(),
                "—".to_owned(),
                "—".to_owned(),
            ),
        };
        let _ = writeln!(
            md,
            "| **{}** | {} | `{}` | {} | {} | {} | {} | **{}** | {} |",
            g.title,
            g.workload,
            g.budget_label,
            p50,
            p95,
            p99,
            max,
            g.status,
            markdown_table_cell(&g.notes)
        );
    }

    if !report.latency_buckets.is_empty() {
        md.push_str("\n### Latency by Workload Bucket\n\n");
        md.push_str("| Gate | Bucket | Samples | p50 | p95 | Max | Status |\n");
        md.push_str("| --- | --- | ---: | ---: | ---: | ---: | :---: |\n");
        for bucket in &report.latency_buckets {
            let p95 = match bucket.p95_limit_ms {
                Some(_) => format!("{:.3} ms", bucket.stats.p95),
                None => "—".to_owned(),
            };
            let _ = writeln!(
                md,
                "| `{}` | {} | {} | {:.3} ms | {p95} | {:.3} ms | {} |",
                bucket.gate_id,
                bucket.name,
                bucket.stats.count,
                bucket.stats.p50,
                bucket.stats.max,
                bucket.status_label()
            );
        }
    }

    md.push_str("\n### Methodology & Scope Notes\n\n");
    md.push_str(
        "- **Store Working-Set RSS (Headless)**: Runs `shale-bench working-set-probe` in an isolated child process that only calls `Store::list_conversations` and `Store::load_tree`. It does **not** initialize GPUI, load fonts, run text layout, or allocate GPU buffers; full-GUI application RAM with 50 chats × 500 messages loaded is **not yet measured**.\n",
    );
    md.push_str(
        "- **4-Way Arena Flush CPU, Tokens Dropped (Headless)**: Measures only headless 8 ms coalescer flush CPU (string append + incremental Markdown block splitting) and verifies dropped *tokens* against a local mock SSE server. It does **not** measure end-to-end token-to-pixel latency or UI dropped frames; both are **not yet measured**.\n",
    );
    md.push_str(
        "- **Buckets and passes**: Gates 2 and 8a-8c split their work into the buckets listed above. Every enforced bucket must meet its ceilings; the 20 KB and 50 KB replies of Gate 8b are only reported. The same work is repeated and the shortest time of each sample is kept, because other programs on a busy machine can only make a sample slower.\n",
    );
    md.push_str(
        "- **Core & Storage Microbenchmarks**: `ConversationTree` load/switch, SQLite FTS5 search, Local Knowledge Base hybrid search, and the shareable HTML export time headless `shale-core` and `shale-store` crate paths directly without GUI rendering.\n",
    );
    md.push_str(
        "- **Headless GPUI Proxies (`gate8a`–`gate8c`)**: Measure CPU-side GPUI input, layout and paint in a headless `TestAppContext` without GPU presentation or display scanout. Gate 8a scrolls a mixed thread with wheel events, 8b streams into replies of up to 50 KB up to the frame that shows the text (without the wait of up to 8 ms in the stream coalescer), and 8c sends real key events; hardware GPU scroll pacing, end-to-end token-to-pixel latency, and hardware keystroke-to-glyph latency remain **not yet measured**. The app fades new text in over 280 ms of real time. 8b sends its deltas back to back instead of every 8 ms or more, so more pieces fade at once than in the app, and the first frame that holds the text paints it almost transparent.\n",
    );
    if any_app_measured {
        let env_label = if software_rasterizer {
            "a software rasterizer (e.g., Xvfb/Lavapipe)"
        } else {
            "native hardware GPU"
        };
        let pss_note = match gate9b.and_then(|g| extract_pss_summary(&g.notes)) {
            Some(pss) => format!("PSS was captured on this host ({pss})"),
            None => format!(
                "PSS remains **not yet measured** ({})",
                missing_pss_reason(gate9b)
            ),
        };
        let _ = writeln!(
            md,
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Executed under {env_label} using isolated blank profiles. Cold-start timing stops at the `SHALE_BENCH_READY_FILE` cue (GPUI's `on_next_frame` callback; it does not establish visible history hydration or display scanout). `gate9b_idle_rss` samples the settled empty-window process tree rather than a loaded 50-chat workspace; {pss_note}."
        );
    } else if any_app_enabled {
        md.push_str(
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Enabled, but failed without verified samples (see Section 1 gate notes for the reason). Cold start is defined by the `SHALE_BENCH_READY_FILE` readiness cue; live cold start, idle RSS/PSS, and idle CPU remain **not yet measured**.\n",
        );
    } else {
        md.push_str(
            "- **Real-Binary App Runtime Gates (`gate9a`–`gate9c`)**: Skipped in this run (`--app-gates` not enabled or display/binary unavailable); live cold start (`SHALE_BENCH_READY_FILE`), empty-window idle RSS/PSS, and background idle CPU remain **not yet measured**.\n",
        );
    }

    md.push_str("\n## 2. 4-Way Parallel Arena SSE Stream Telemetry (Headless)\n\n");
    md.push_str(
        "Headless `shale-providers` + `shale-core::markdown` telemetry against the local deterministic mock SSE server (no GPU layout or painting):\n\n",
    );
    md.push_str("| Column | Model | Tokens | Coalesced Flushes | Markdown Blocks | TTFT (ms) | Total (ms) | Stream Rate (tok/s) |\n");
    md.push_str("| :---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for col in &report.arena_detail.columns {
        let _ = writeln!(
            md,
            "| {} | `{}` | {} | {} | {} | {} | {} | {:.1} |",
            col.column_index + 1,
            col.model_id,
            col.token_chunks_received,
            col.coalesced_flushes,
            col.markdown_blocks_parsed,
            col.latency.ttft_ms,
            col.latency.total_ms,
            col.latency.tokens_per_sec,
        );
    }

    let kd = &report.knowledge_detail;
    let corpus_mib = (kd.corpus_bytes as f64) / (1024.0 * 1024.0);
    let db_mib = (kd.db_bytes as f64) / (1024.0 * 1024.0);
    md.push_str("\n## 3. Local Knowledge Base Indexing & Hybrid Search Telemetry (Headless)\n\n");
    md.push_str("| Metric | Value |\n");
    md.push_str("| --- | ---: |\n");
    let _ = writeln!(
        md,
        "| Documents Indexed | {} ({} `.md`, {} `.rs`, {} `.ts`, {} `.txt`) |",
        kd.files_indexed, kd.markdown_docs, kd.rust_docs, kd.typescript_docs, kd.plaintext_docs
    );
    let _ = writeln!(md, "| Chunks Written | {} |", kd.chunks_written);
    let _ = writeln!(
        md,
        "| Corpus / Index Size | {:.2} MiB corpus / {:.2} MiB SQLite+WAL |",
        corpus_mib, db_mib
    );
    let _ = writeln!(md, "| Indexing Wall Time | {:.1} ms |", kd.index_elapsed_ms);
    let _ = writeln!(
        md,
        "| Indexing Throughput | {:.1} docs/sec ({:.1} chunks/sec) |",
        kd.index_docs_per_sec, kd.index_chunks_per_sec
    );
    let _ = writeln!(
        md,
        "| Hybrid Queries (BM25 + Vector RRF) | {}/{} with hits ({} cited passages) |",
        kd.queries_with_hits, kd.query_count, kd.total_passages_returned
    );
    let _ = writeln!(
        md,
        "| Hybrid Query Latency (p50 / p95 / p99 / max) | {:.3} / {:.3} / {:.3} / {:.3} ms |",
        kd.query_latency_ms.p50,
        kd.query_latency_ms.p95,
        kd.query_latency_ms.p99,
        kd.query_latency_ms.max
    );

    if any_app_enabled {
        md.push_str("\n## 4. Full-GUI Desktop & Cross-Application Targets\n\n");
    } else {
        md.push_str("\n## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets\n\n");
    }

    if any_app_measured {
        if software_rasterizer {
            let _ = writeln!(
                md,
                "Real-binary app runtime gates ran under a **software rasterizer** (`{}`) in this report using the `SHALE_BENCH_READY_FILE` readiness cue (GPUI next-frame hook). Their software-rasterizer CI results are reflected in the Status column below, while native hardware-GPU cold start/idle RSS, loaded full-GUI working-set RAM, hardware GPU scroll/streaming/glyph latency, PSS when unavailable, and third-party competitor baselines remain **not yet measured**:\n",
                hw.gpu_and_display
            );
        } else {
            let _ = writeln!(
                md,
                "Real-binary app runtime gates ran on **native hardware GPU** (`{}`) in this report using the `SHALE_BENCH_READY_FILE` readiness cue (GPUI next-frame hook; does not establish visible history hydration or display scanout). Their measured results (including PASS/FAIL outcomes) are reflected in the Status column below. Remaining desktop metrics not covered by this run — loaded full-GUI working-set RAM, hardware GPU scroll/streaming/glyph latency, PSS when unavailable on the host, and third-party competitor baselines — remain **not yet measured**:\n",
                hw.gpu_and_display
            );
        }
    } else if any_app_enabled {
        md.push_str(
            "Real-binary app runtime gates (`gate9a`–`gate9c`) were enabled in this run, but **failed before collecting verified measurements**. Their failure reasons are reflected below; live desktop targets and third-party competitor baselines remain **not yet measured**:\n\n",
        );
    } else {
        md.push_str(
            "Real-binary app runtime gates (`gate9a`–`gate9c`) were skipped in this run, and third-party desktop clients are not benchmarked by `shale-bench ci`. **None of the live full-GUI metrics or Electron competitor baselines below have been measured yet**, and no claims are made for them until captured with `--app-gates` / `shale-bench compare` on real Metal (macOS) or hardware Vulkan/DirectX (Linux/Windows) workstations:\n\n",
        );
    }

    let cold_start_status =
        format_cold_start_section4_status(gate9a, outcome9a, software_rasterizer);
    let idle_rss_status = format_idle_rss_section4_status(gate9b, outcome9b, software_rasterizer);
    let idle_cpu_status = format_idle_cpu_section4_status(
        gate9c,
        outcome9c,
        software_rasterizer,
        report.desktop_budgets.idle_cpu_max_pct,
    );

    md.push_str(
        "| Metric | Design Target | Status | Competitor Baseline | Measurement Command |\n",
    );
    md.push_str("| --- | --- | :---: | --- | --- |\n");
    let _ = writeln!(
        md,
        "| Cold start to first frame | `p50 < {:.0} ms` | {cold_start_status} | Run `shale-bench compare` on target hardware | `cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv` |",
        report.desktop_budgets.cold_start_p50_ms
    );
    let _ = writeln!(
        md,
        "| Idle full process-tree RSS / PSS | `p50 < {:.0} MiB` | {idle_rss_status} | Run `shale-bench compare` on target hardware | Sums main + all Electron renderer/GPU/utility child processes |",
        report.desktop_budgets.idle_tree_rss_p50_mib
    );
    let _ = writeln!(
        md,
        "| Full-GUI working-set RAM (50 chats × 500 msgs, incl. GPUI/fonts/GPU) | `< {:.0} MiB` | Not yet measured | Not yet measured | Measure live GUI process tree on desktop hardware |",
        report.budgets.working_set_rss_max_mib
    );
    md.push_str(
        "| Token-to-pixel streaming latency & 4-way Arena dropped frames | `< 1 frame` / `0 dropped frames` | Not yet measured | Not yet measured | Requires live GPU frame-timing instrumentation on desktop hardware |\n",
    );
    let _ = writeln!(
        md,
        "| 10,000-message GPU scroll frame pacing | `p50 < {:.1} ms` (`p95 < {:.1} ms`) | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8a_scroll_10k_frame_pacing`) | Run on hardware Metal/Vulkan/DirectX display | `cargo run --release -p shale-bench -- native-latency --messages 10000 --per-chat 10000 --out-json native_latency.json --out-md native_latency.md` |",
        report.desktop_budgets.scroll_frame_p50_ms, report.desktop_budgets.scroll_frame_p95_ms
    );
    let _ = writeln!(
        md,
        "| Token arrival to pixels | `p95 < {:.1} ms` (< 1 frame @ 120 Hz) | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8b_token_to_pixels`) | Not yet measured | `cargo run --release -p shale-bench -- ci --fail-on-budget` |",
        report.desktop_budgets.token_to_pixels_p95_ms
    );
    let _ = writeln!(
        md,
        "| Keystroke to glyph | `p95 < {:.1} ms` | Not yet measured on hardware GPU (headless GPUI CPU proxy in `gate8c_keystroke_to_glyph`) | Not yet measured | `cargo run --release -p shale-bench -- native-latency --out-json native_latency.json --out-md native_latency.md` |",
        report.desktop_budgets.keystroke_to_glyph_p95_ms
    );
    let _ = writeln!(
        md,
        "| Idle CPU (background) | `< {:.1}%` (~0%) | {idle_cpu_status} | Not yet measured | `cargo run --release -p shale-bench -- ci --app-gates --fail-on-budget` |\n",
        report.desktop_budgets.idle_cpu_max_pct
    );

    md.push_str("### Reproducing Benchmarks Locally\n\n");
    md.push_str("```bash\n");
    md.push_str("# 1. Run all 14 CI performance gates (gates 9a-9c launch the release app and need a display)\n");
    md.push_str("cargo build --release -p shale-app\n");
    md.push_str("cargo run --release -p shale-bench -- ci --app-gates --out-md BENCHMARKS.md --out-csv bench_results.csv --fail-on-budget\n\n");
    md.push_str("# 2. Generate identical 1k / 10k / 100k SQLite, JSON, and ChatGPT archives\n");
    md.push_str(
        "cargo run --release -p shale-bench -- seed --preset all --out-dir ./bench-corpus\n\n",
    );
    md.push_str("# 3. Launch deterministic 80 tok/s OpenAI-compatible mock SSE server\n");
    md.push_str(
        "cargo run --release -p shale-bench -- mock-server --port 11499 --tps 80 --ttft-ms 120\n\n",
    );
    md.push_str("# 4. Run 20-iteration cold-launch & full process-tree RSS/PSS comparison\n");
    md.push_str("cargo run --release -p shale-bench -- compare --apps shale,cherry-studio,chatbox --runs 20 --out compare.csv\n\n");
    md.push_str("# 5. Measure native-window keystroke-to-present & 10k-thread scroll presentation latency\n");
    md.push_str("cargo run --release -p shale-bench -- native-latency --messages 10000 --per-chat 10000 --out-json native_latency.json --out-md native_latency.md\n");
    md.push_str("```\n");

    md
}

/// Formats a [`CiSuiteReport`] as RFC 4180 CSV.
#[must_use]
pub fn format_ci_csv(report: &CiSuiteReport) -> String {
    let hw = &report.hardware;
    let mut csv = String::with_capacity(2048);
    csv.push_str(
        "timestamp_utc,os,arch,cpu,build_profile,gate_id,title,unit,budget_limit,samples,min,p50,p95,p99,max,status,notes\n",
    );

    for g in &report.gates {
        let (samples, min, p50, p95, p99, max) = match g.stats {
            Some(s) => (
                s.count.to_string(),
                format!("{:.4}", s.min),
                format!("{:.4}", s.p50),
                format!("{:.4}", s.p95),
                format!("{:.4}", s.p99),
                format!("{:.4}", s.max),
            ),
            None => (
                "0".to_owned(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };

        let cols = [
            csv_escape(&hw.timestamp_utc),
            csv_escape(&hw.os),
            csv_escape(&hw.arch),
            csv_escape(&hw.cpu_summary()),
            csv_escape(&hw.build_profile),
            csv_escape(&g.gate_id),
            csv_escape(&g.title),
            csv_escape(&g.unit),
            format!("{:.4}", g.budget_limit),
            samples,
            min,
            p50,
            p95,
            p99,
            max,
            csv_escape(&g.status.to_string()),
            csv_escape(&g.notes),
        ];
        csv.push_str(&cols.join(","));
        csv.push('\n');
    }

    csv
}
