//! Fast CI-safe integration test exercising `shale-bench soak` end-to-end.
//!
//! Runs a 36-cycle soak smoke pass against the built-in mock SSE server,
//! file-backed SQLite WAL+FTS5 store, local RAG knowledge index, and
//! `ShaleUiState` caches to verify zero dropped tokens, clean mid-stream
//! cancellations, bounded SQLite WAL size, bounded UI caches, flat post-warmup
//! RSS, and valid JSON/Markdown trajectory reports.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_bench::{SoakConfig, format_soak_json, format_soak_markdown, run_soak_benchmark};

#[tokio::test]
async fn soak_smoke_36_cycles_keeps_rss_wal_and_caches_bounded() {
    let cfg = SoakConfig::smoke(36, 10);
    let report = run_soak_benchmark(&cfg)
        .await
        .expect("soak smoke benchmark should complete cleanly");

    assert!(
        report.evaluation.passed,
        "expected soak smoke to pass all stability budgets, failures: {:?}",
        report.evaluation.failure_reasons
    );
    assert!(report.evaluation.rss_within_budget);
    assert!(report.evaluation.wal_within_budget);
    assert!(report.evaluation.zero_dropped_tokens);
    assert!(report.evaluation.cancellations_honored);
    assert!(report.evaluation.caches_bounded);

    // Verify all required workload dimensions were genuinely exercised.
    assert!(
        report.workload.completed_streams >= 20,
        "expected sustained completed SSE streams, got {}",
        report.workload.completed_streams
    );
    assert!(
        report.workload.cancelled_streams >= 10,
        "expected sustained mid-stream cancellations, got {}",
        report.workload.cancelled_streams
    );
    assert_eq!(report.workload.missed_cancellations, 0);
    assert_eq!(report.workload.dropped_tokens, 0);
    assert!(report.workload.conversation_switches >= cfg.cycles);
    assert!(report.workload.branch_creations >= 10);
    assert!(report.workload.branch_switches >= 10);
    assert!(report.workload.arena_runs >= 5);
    assert!(report.workload.arena_cancellations >= 1);
    assert!(report.workload.rag_queries >= 5);
    assert!(report.workload.rag_queries_with_hits >= 5);
    assert!(report.workload.rag_reindexes >= 2);
    assert!(report.workload.fts_queries >= 5);
    assert!(report.workload.wal_checkpoints >= 3);
    assert!(report.warmup_rss_bytes > 0);
    assert!(report.final_rss_bytes > 0);
    assert!(
        report
            .trajectory
            .iter()
            .any(|s| s.is_warmup_anchor && s.cycle == cfg.warmup_cycles),
        "trajectory must contain warmup anchor sample at cycle {}",
        cfg.warmup_cycles
    );
    assert_eq!(
        report.trajectory.last().map(|s| s.cycle),
        Some(cfg.cycles),
        "trajectory must terminate at final cycle"
    );

    // Verify JSON and Markdown reports serialize and contain trajectory details.
    let json = format_soak_json(&report).expect("serialize soak JSON");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid soak JSON");
    assert_eq!(parsed["evaluation"]["passed"], serde_json::json!(true));
    assert!(
        parsed["trajectory"]
            .as_array()
            .is_some_and(|a| a.len() >= 4)
    );

    let md = format_soak_markdown(&report);
    assert!(md.contains("# Shale Soak Memory & WAL Stability Report"));
    assert!(md.contains("**PASS**"));
    assert!(md.contains("## RSS & WAL Trajectory"));
    assert!(md.contains("(warmup)"));
}

#[test]
fn soak_cli_subcommand_writes_json_and_markdown_reports() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let json_path = dir.path().join("soak_report.json");
    let md_path = dir.path().join("soak_report.md");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_shale-bench"))
        .args([
            "soak",
            "--cycles",
            "16",
            "--warmup",
            "5",
            "--max-rss-growth-mib",
            "15.0",
            "--out",
        ])
        .arg(&json_path)
        .arg("--out-md")
        .arg(&md_path)
        .output()
        .expect("run shale-bench soak CLI");

    assert!(
        output.status.success(),
        "shale-bench soak failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json_raw = std::fs::read_to_string(&json_path).expect("read JSON report");
    let parsed: serde_json::Value = serde_json::from_str(&json_raw).expect("parse JSON report");
    assert_eq!(parsed["config"]["cycles"], serde_json::json!(16));
    assert_eq!(parsed["config"]["warmup_cycles"], serde_json::json!(5));
    assert_eq!(parsed["evaluation"]["passed"], serde_json::json!(true));

    let md_raw = std::fs::read_to_string(&md_path).expect("read Markdown report");
    assert!(md_raw.contains("# Shale Soak Memory & WAL Stability Report"));
    assert!(md_raw.contains("16 cycles, warmup anchor @ cycle 5"));
}
