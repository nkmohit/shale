//! Writes the results as JSON and Markdown.

use std::fmt::Write as _;

use anyhow::{Context, Result};

use crate::budgets::SOAK_MAX_UI_CITATIONS;

use super::SoakReport;
use super::evaluate::bytes_to_mib;

/// Serializes a [`SoakReport`] as pretty-printed JSON.
pub fn format_soak_json(report: &SoakReport) -> Result<String> {
    serde_json::to_string_pretty(report).context("failed to serialize soak benchmark report JSON")
}

/// Formats a [`SoakReport`] as a publication-grade Markdown trajectory report.
#[must_use]
pub fn format_soak_markdown(report: &SoakReport) -> String {
    let hw = &report.hardware;
    let cfg = &report.config;
    let eval = &report.evaluation;
    let w = &report.workload;
    let mut md = String::with_capacity(4096);

    md.push_str("# Shale Soak Memory & WAL Stability Report\n\n");
    let _ = writeln!(
        md,
        "**Verdict:** **{}** ({} cycles, warmup anchor @ cycle {}, elapsed {:.2} s)\n",
        if eval.passed { "PASS" } else { "FAIL" },
        cfg.cycles,
        cfg.warmup_cycles,
        report.elapsed_ms / 1_000.0
    );

    if !eval.failure_reasons.is_empty() {
        md.push_str("### Budget Failures\n\n");
        for reason in &eval.failure_reasons {
            let _ = writeln!(md, "- {reason}");
        }
        md.push('\n');
    }

    md.push_str("## Host & Build Environment\n\n");
    md.push_str("| Property | Value |\n");
    md.push_str("| --- | --- |\n");
    let _ = writeln!(md, "| Timestamp (UTC) | `{}` |", hw.timestamp_utc);
    let _ = writeln!(md, "| Operating System | {} (`{}`) |", hw.os, hw.kernel);
    let _ = writeln!(md, "| Architecture | `{}` |", hw.arch);
    let _ = writeln!(md, "| CPU | {} |", hw.cpu_summary());
    let _ = writeln!(md, "| System RAM | {} MiB |", hw.total_ram_mb);
    let _ = writeln!(md, "| Rust Toolchain | `{}` |", hw.rustc_version);
    let _ = writeln!(md, "| Build Profile | `{}` |", hw.build_profile);
    let _ = writeln!(md, "| Deterministic Seed | `0x{:016X}` |\n", cfg.seed);

    md.push_str("## Stability Budgets & Summary\n\n");
    md.push_str("| Metric | Observed | Budget | Status |\n");
    md.push_str("| --- | ---: | ---: | :---: |\n");
    let _ = writeln!(
        md,
        "| Warmup Anchor RSS (cycle {}) | {:.2} MiB | baseline | — |",
        cfg.warmup_cycles, report.warmup_rss_mib
    );
    let _ = writeln!(
        md,
        "| Final RSS (cycle {}) | {:.2} MiB | — | — |",
        cfg.cycles, report.final_rss_mib
    );
    let _ = writeln!(
        md,
        "| Post-Warmup Peak RSS | {:.2} MiB | — | — |",
        report.peak_post_warmup_rss_mib
    );
    let _ = writeln!(
        md,
        "| Post-Warmup RSS Growth | {:+.2} MiB ({:+.1}%) | <= {:.2} MiB and <= {:.1}% | **{}** |",
        report.rss_growth_mib,
        report.rss_growth_pct,
        cfg.max_rss_growth_mib,
        cfg.max_rss_growth_pct,
        if eval.rss_within_budget {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Post-Warmup RSS Slope | {:+.3} MiB / 100 cycles | ~0 MiB / 100 cycles | — |",
        report.rss_slope_mib_per_100_cycles
    );
    let _ = writeln!(
        md,
        "| SQLite Peak / Final WAL | {:.2} / {:.2} MiB | <= {:.2} MiB | **{}** |",
        report.peak_wal_mib,
        report.final_wal_mib,
        cfg.max_wal_mib,
        if eval.wal_within_budget {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Final SQLite DB Size | {:.2} MiB | steady-state | — |",
        report.final_db_mib
    );
    let _ = writeln!(
        md,
        "| Dropped / Mismatched Tokens | {} | 0 | **{}** |",
        w.dropped_tokens,
        if eval.zero_dropped_tokens {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Missed Required Cancellations | {} | 0 | **{}** |",
        w.missed_cancellations,
        if eval.cancellations_honored {
            "PASS"
        } else {
            "FAIL"
        }
    );
    let _ = writeln!(
        md,
        "| Cached UI Message Citations | {} | <= {SOAK_MAX_UI_CITATIONS} | **{}** |\n",
        report.final_ui_citations_cached,
        if eval.caches_bounded { "PASS" } else { "FAIL" }
    );

    md.push_str("## Workload Counters\n\n");
    md.push_str("| Subsystem Action | Count |\n");
    md.push_str("| --- | ---: |\n");
    let _ = writeln!(md, "| Completed SSE Streams | {} |", w.completed_streams);
    let _ = writeln!(
        md,
        "| Mid-Stream SSE Cancellations | {} |",
        w.cancelled_streams
    );
    let _ = writeln!(
        md,
        "| Missed Required Cancellations | {} |",
        w.missed_cancellations
    );
    let _ = writeln!(
        md,
        "| Total Tokens Streamed | {} |",
        w.total_tokens_streamed
    );
    let _ = writeln!(
        md,
        "| Coalesced Stream Flushes | {} |",
        w.total_coalesced_flushes
    );
    let _ = writeln!(
        md,
        "| Markdown Blocks Parsed | {} |",
        w.total_markdown_blocks_parsed
    );
    let _ = writeln!(
        md,
        "| Conversation Switches | {} |",
        w.conversation_switches
    );
    let _ = writeln!(
        md,
        "| Branch Creations / Switches | {} / {} |",
        w.branch_creations, w.branch_switches
    );
    let _ = writeln!(
        md,
        "| Conversations Rotated | {} |",
        w.conversations_rotated
    );
    let _ = writeln!(
        md,
        "| 4-Column Arena Runs / Cancellations | {} / {} |",
        w.arena_runs, w.arena_cancellations
    );
    let _ = writeln!(
        md,
        "| Local RAG Queries (with hits) | {} ({}) |",
        w.rag_queries, w.rag_queries_with_hits
    );
    let _ = writeln!(md, "| Incremental RAG Re-Indexes | {} |", w.rag_reindexes);
    let _ = writeln!(md, "| SQLite FTS5 Queries | {} |", w.fts_queries);
    let _ = writeln!(
        md,
        "| SQLite WAL Checkpoints (busy) | {} ({}) |",
        w.wal_checkpoints, w.wal_checkpoint_busy_count
    );
    let _ = writeln!(
        md,
        "| Mock SSE Server Requests Served | {} |\n",
        w.mock_requests_served
    );

    md.push_str("## RSS & WAL Trajectory\n\n");
    md.push_str("| Cycle | Elapsed (s) | RSS (MiB) | PSS (MiB) | DB (MiB) | WAL (MiB) | Peak Window WAL (MiB) | Chats | Messages | Citations |\n");
    md.push_str("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for s in &report.trajectory {
        let cycle_label = if s.is_warmup_anchor {
            format!("{} (warmup)", s.cycle)
        } else {
            s.cycle.to_string()
        };
        let pss_str = s.pss_kb.map_or_else(
            || "—".to_owned(),
            |kb| format!("{:.2}", (kb as f64) / 1_024.0),
        );
        let _ = writeln!(
            md,
            "| {} | {:.2} | {:.2} | {} | {:.2} | {:.3} | {:.3} | {} | {} | {} |",
            cycle_label,
            s.elapsed_ms / 1_000.0,
            s.rss_mib,
            pss_str,
            bytes_to_mib(s.db_bytes),
            bytes_to_mib(s.wal_bytes),
            bytes_to_mib(s.peak_wal_since_prev_bytes),
            s.stored_conversations,
            s.stored_messages,
            s.ui_citations_cached
        );
    }

    md
}
