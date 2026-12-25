use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use tempfile::TempDir;

use crate::budgets::{CiBudgets, DesktopBudgets, GateMeasurement, GateStatus};
use crate::hardware::HardwareInfo;
use crate::knowledge::KnowledgeBenchDetail;
use crate::mock_server::ArenaThroughputReport;
use crate::seed::DEFAULT_SEED;
use crate::stats::SummaryStats;

use super::binary::{
    bench_release_binary_size, release_binary_candidates, resolve_bench_binary_with,
};
use super::report::{
    GATE_COLD_START_ID, GATE_IDLE_CPU_ID, GATE_IDLE_RSS_ID, format_ci_markdown, markdown_table_cell,
};
use super::workloads::{MIN_MESSAGES_FOR_EXPECTED_HITS, bench_sqlite_fts5};
use super::{CiRunConfig, CiSuiteReport};

#[test]
fn markdown_table_cell_keeps_multi_line_app_output_in_one_row() {
    assert_eq!(
        markdown_table_cell("run 1 exited:\npanic | here\r\nend"),
        "run 1 exited:<br>panic \\| here<br>end"
    );
}

#[test]
fn release_binary_candidates_append_exe_suffix_on_windows() {
    let win = release_binary_candidates(Some("C:\\build\\target"), ".exe");
    assert!(
        win.iter()
            .any(|p| p.ends_with(Path::new("release").join("shale.exe")))
    );
    assert!(
        win.iter()
            .any(|p| p.ends_with(Path::new("release").join("shale-app.exe")))
    );

    let unix = release_binary_candidates(None, "");
    assert_eq!(
        unix,
        vec![
            PathBuf::from("target").join("release").join("shale"),
            PathBuf::from("target").join("release").join("shale-app"),
        ]
    );
}

#[test]
fn resolve_bench_binary_respects_priority_and_cargo_build_dir_layout() -> Result<()> {
    let dir = TempDir::new()?;
    let explicit_bin = dir.path().join("explicit-bench");
    let env_bin = dir.path().join("env-bench");
    let self_bin = dir.path().join("shale-bench");
    fs::write(&explicit_bin, b"explicit")?;
    fs::write(&env_bin, b"env")?;
    fs::write(&self_bin, b"self")?;

    // 1. Explicit path beats SHALE_BENCH_BIN and current_exe.
    let resolved = resolve_bench_binary_with(
        Some(&explicit_bin),
        Some(&env_bin),
        Some(&self_bin),
        None,
        "",
        |_| true,
    );
    assert_eq!(resolved, Some(explicit_bin));

    // 2. SHALE_BENCH_BIN beats current_exe when explicit is absent.
    let resolved =
        resolve_bench_binary_with(None, Some(&env_bin), Some(&self_bin), None, "", |_| true);
    assert_eq!(resolved, Some(env_bin));

    // 3. current_exe is used when it accepts working-set-probe.
    let resolved = resolve_bench_binary_with(None, None, Some(&self_bin), None, "", |_| true);
    assert_eq!(resolved, Some(self_bin));

    // 4. Nested Cargo build-dir layout (`target/debug/build/shale-bench/<hash>/out/<test>`)
    //    walks ancestors to locate `target/debug/shale-bench.exe`.
    let nested_out = dir
        .path()
        .join("target")
        .join("debug")
        .join("build")
        .join("shale-bench")
        .join("deadbeef")
        .join("out");
    fs::create_dir_all(&nested_out)?;
    let test_exe = nested_out.join("bench_suite-deadbeef.exe");
    let debug_bench = dir
        .path()
        .join("target")
        .join("debug")
        .join("shale-bench.exe");
    fs::write(&test_exe, b"test")?;
    fs::write(&debug_bench, b"bench")?;

    let resolved = resolve_bench_binary_with(None, None, Some(&test_exe), None, ".exe", |_| false);
    assert_eq!(resolved, Some(debug_bench));

    // 5. CARGO_TARGET_DIR fallback finds target/{debug,release}/shale-bench.
    let isolated_dir = TempDir::new()?;
    let target_dir = isolated_dir.path().join("custom-target");
    let release_dir = target_dir.join("release");
    fs::create_dir_all(&release_dir)?;
    let release_bench = release_dir.join("shale-bench");
    fs::write(&release_bench, b"release")?;

    let unrelated_exe = isolated_dir.path().join("unrelated-runner");
    fs::write(&unrelated_exe, b"other")?;
    let resolved = resolve_bench_binary_with(
        None,
        None,
        Some(&unrelated_exe),
        Some(&target_dir),
        "",
        |_| false,
    );
    assert_eq!(resolved, Some(release_bench));
    Ok(())
}

#[test]
fn fts5_queries_find_what_each_bucket_promises() -> Result<()> {
    // The smallest corpus whose hits are checked. Timings of a debug build mean nothing.
    let mut config = CiRunConfig::default().with_message_scale(MIN_MESSAGES_FOR_EXPECTED_HITS);
    config.latency_passes = 1;
    config.budgets.fts5_100k_p50_ms = f64::MAX;
    config.budgets.fts5_100k_p95_ms = f64::MAX;
    let (gate, buckets) = bench_sqlite_fts5(&config)?;
    assert_eq!(gate.status, GateStatus::Pass, "{}", gate.notes);
    assert_eq!(buckets.len(), 6);
    Ok(())
}

#[test]
fn bench_release_binary_size_enforces_compressed_and_raw_caps() -> Result<()> {
    let dir = TempDir::new()?;
    let bin = dir.path().join("shale-mock");
    // 100 KiB of repeated bytes compresses to well under 1 KiB.
    fs::write(&bin, vec![0x42u8; 100_000])?;

    let mut cfg = CiRunConfig {
        binary_path: Some(bin),
        ..CiRunConfig::default()
    };
    cfg.budgets.release_binary_max_bytes = 5_000;
    cfg.budgets.release_binary_raw_max_bytes = 200_000;
    let pass = bench_release_binary_size(&cfg);
    assert_eq!(pass.status, GateStatus::Pass);
    assert!(pass.notes.contains("compressed"));
    assert!(pass.notes.contains("raw"));

    // Exceeds raw sanity cap even though compressed size is tiny.
    cfg.budgets.release_binary_raw_max_bytes = 50_000;
    let raw_fail = bench_release_binary_size(&cfg);
    assert_eq!(raw_fail.status, GateStatus::Fail);

    // Exceeds compressed download cap while under raw sanity cap.
    cfg.budgets.release_binary_raw_max_bytes = 200_000;
    cfg.budgets.release_binary_max_bytes = 10;
    let comp_fail = bench_release_binary_size(&cfg);
    assert_eq!(comp_fail.status, GateStatus::Fail);

    Ok(())
}

fn sample_hardware(os: &str, gpu_and_display: &str) -> HardwareInfo {
    HardwareInfo {
        timestamp_utc: "2026-12-19T18:00:00Z".to_owned(),
        os: os.to_owned(),
        kernel: "test-kernel".to_owned(),
        arch: "aarch64".to_owned(),
        cpu_model: "Apple M1 Max".to_owned(),
        logical_cores: 10,
        total_ram_mb: 65_536,
        gpu_and_display: gpu_and_display.to_owned(),
        rustc_version: "rustc 1.100.1".to_owned(),
        build_profile: "release".to_owned(),
    }
}

fn sample_report(hardware: HardwareInfo, gates: Vec<GateMeasurement>) -> CiSuiteReport {
    CiSuiteReport {
        hardware,
        seed: DEFAULT_SEED,
        gates,
        latency_buckets: Vec::new(),
        arena_detail: ArenaThroughputReport {
            columns: Vec::new(),
            total_tokens_received: 800,
            expected_total_tokens: 800,
            dropped_tokens: 0,
            exact_content_match: true,
            wall_time_ms: 2_500.0,
            aggregate_tokens_per_sec: 320.0,
            flush_cpu_stats_ms: SummaryStats::single(0.01),
            total_flushes: 320,
            total_markdown_blocks_parsed: 330,
        },
        knowledge_detail: KnowledgeBenchDetail {
            doc_count: 1_000,
            files_indexed: 1_000,
            files_skipped: 0,
            chunks_written: 1_200,
            index_elapsed_ms: 1_000.0,
            index_docs_per_sec: 1_000.0,
            index_chunks_per_sec: 1_200.0,
            corpus_bytes: 2_000_000,
            db_bytes: 12_000_000,
            query_count: 30,
            queries_with_hits: 30,
            total_passages_returned: 240,
            markdown_docs: 300,
            rust_docs: 300,
            typescript_docs: 200,
            plaintext_docs: 200,
            query_latency_ms: SummaryStats::single(4.2),
        },
        budgets: CiBudgets::default(),
        desktop_budgets: DesktopBudgets::default(),
    }
}

fn section4_row<'a>(md: &'a str, metric_prefix: &str) -> &'a str {
    let sec4 = md
        .split("## 4.")
        .nth(1)
        .expect("Section 4 must be present in markdown");
    sec4.lines()
        .find(|line| line.starts_with(&format!("| {metric_prefix} |")))
        .unwrap_or_else(|| panic!("missing Section 4 row starting with '| {metric_prefix} |'"))
}

fn assert_section4_table_has_five_columns(md: &str) {
    let sec4 = md.split("## 4.").nth(1).expect("Section 4 present");
    let table_lines: Vec<&str> = sec4
        .lines()
        .skip_while(|line| !line.starts_with("| Metric |"))
        .take_while(|line| line.starts_with('|'))
        .collect();
    assert!(
        table_lines.len() >= 10,
        "expected header + separator + 8 metric rows in Section 4, got {}",
        table_lines.len()
    );
    for line in table_lines {
        let unescaped_pipes = line.matches('|').count() - line.matches("\\|").count();
        assert_eq!(
            unescaped_pipes, 6,
            "every Section 4 table row must have 5 columns (6 pipes): {line}"
        );
    }
}

#[test]
fn format_ci_markdown_reflects_measured_failed_native_app_gates_and_unavailable_pss() {
    let gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "7 isolated launches of `target/release/shale`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 150 ms".to_owned(),
            budget_limit: 150.0,
            stats: Some(SummaryStats::from_samples(&[
                155.40, 157.10, 158.90, 159.37, 162.50, 363.44, 450.24,
            ])),
            status: GateStatus::Fail,
            notes: "7/7 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "7 runs, full process tree after 5000 ms settle".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 50 MiB".to_owned(),
            budget_limit: 50.0,
            stats: Some(SummaryStats::from_samples(&[
                70.64, 70.68, 70.70, 70.75, 70.82, 70.95, 71.00,
            ])),
            status: GateStatus::Fail,
            notes: "7/7 runs sampled; PSS n/a; settled 5000 ms (native hardware GPU)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "7 runs, 4000 ms idle window after 5000 ms settle".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: Some(SummaryStats::from_samples(&[
                0.18, 0.20, 0.22, 0.25, 0.28, 0.35, 0.40,
            ])),
            status: GateStatus::Pass,
            notes: "7/7 runs sampled over 4000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
        },
    ];

    let report = sample_report(
        sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal, built-in Retina)"),
        gates,
    );
    let md = format_ci_markdown(&report);

    assert_section4_table_has_five_columns(&md);
    assert!(
        !md.to_ascii_lowercase().contains("120 fps"),
        "must never claim unmeasured 120 FPS"
    );
    assert!(md.contains("## 1. Deterministic CI & Real-Binary App Runtime Gates"));
    assert!(md.contains("## 4. Full-GUI Desktop & Cross-Application Targets"));
    assert!(!md.contains("## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets"));

    // Scope paragraph reports exact app gates, results, readiness cue, and unavailable PSS.
    let scope_line = md
        .lines()
        .find(|l| l.starts_with("**Measurement Scope:**"))
        .expect("scope paragraph present");
    assert!(scope_line.contains("on native hardware GPU"));
    assert!(scope_line.contains("gate9a_cold_start_first_frame"));
    assert!(scope_line.contains("159.37 ms"));
    assert!(scope_line.contains("gate9b_idle_rss"));
    assert!(scope_line.contains("70.75 MiB"));
    assert!(scope_line.contains("PSS not yet measured"));
    assert!(scope_line.contains("gate9c_idle_cpu"));
    assert!(scope_line.contains("0.25%"));
    assert!(scope_line.contains("SHALE_BENCH_READY_FILE"));

    // Section 4 Cold start & Idle RSS rows must reflect measured FAIL status, not "Not yet measured".
    let cold_row = section4_row(&md, "Cold start to first frame");
    assert!(cold_row.contains("**FAIL** (native hardware GPU)"));
    assert!(cold_row.contains("159.37 ms"));
    assert!(cold_row.contains("n=7"));
    assert!(cold_row.contains("SHALE_BENCH_READY_FILE"));
    assert!(!cold_row.to_ascii_lowercase().contains("not yet measured"));

    let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
    assert!(rss_row.contains("**FAIL** (native hardware GPU, empty window)"));
    assert!(rss_row.contains("RSS p50 70.75 MiB"));
    assert!(rss_row.contains("n=7"));
    assert!(rss_row.contains("PSS not yet measured (unavailable on host)"));

    let cpu_row = section4_row(&md, "Idle CPU (background)");
    assert!(
        cpu_row
            .contains("**PASS** (native hardware GPU) against CI budget `p50 < 2.0% & p95 < 5.0%`")
    );
    assert!(cpu_row.contains("desktop target `< 1.0%`: met"));
    assert!(cpu_row.contains("0.25%"));
    assert!(cpu_row.contains("n=7"));

    // Unmeasured hardware-GPU / loaded-workspace / competitor metrics remain preserved.
    let ws_row = section4_row(
        &md,
        "Full-GUI working-set RAM (50 chats × 500 msgs, incl. GPUI/fonts/GPU)",
    );
    assert!(ws_row.contains("| Not yet measured | Not yet measured |"));

    let glyph_row = section4_row(&md, "Keystroke to glyph");
    assert!(glyph_row.contains("Not yet measured on hardware GPU"));
    assert!(glyph_row.contains("| Not yet measured |"));

    let token_row = section4_row(&md, "Token arrival to pixels");
    assert!(token_row.contains("Not yet measured on hardware GPU"));
    assert!(token_row.contains("| Not yet measured |"));

    let scroll_row = section4_row(&md, "10,000-message GPU scroll frame pacing");
    assert!(scroll_row.contains("Not yet measured on hardware GPU"));
}

#[test]
fn format_ci_markdown_reflects_passing_native_app_gates_with_pss() {
    let gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "5 isolated launches of `target/release/shale`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 150 ms".to_owned(),
            budget_limit: 150.0,
            stats: Some(SummaryStats::from_samples(&[
                105.0, 108.0, 110.2, 115.0, 120.4,
            ])),
            status: GateStatus::Pass,
            notes: "5/5 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "5 runs, full process tree after 5000 ms settle".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 50 MiB".to_owned(),
            budget_limit: 50.0,
            stats: Some(SummaryStats::from_samples(&[45.0, 46.0, 46.5, 47.0, 48.0])),
            status: GateStatus::Pass,
            notes: "5/5 runs sampled; PSS p50 41.2 MiB; settled 5000 ms (native hardware GPU)"
                .to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "5 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: Some(SummaryStats::from_samples(&[0.10, 0.12, 0.15, 0.18, 0.20])),
            status: GateStatus::Pass,
            notes: "5/5 runs sampled over 2000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
        },
    ];

    let report = sample_report(
        sample_hardware("Ubuntu 24.04", "AMD Radeon RX (Vulkan); Wayland"),
        gates,
    );
    let md = format_ci_markdown(&report);

    assert_section4_table_has_five_columns(&md);
    let cold_row = section4_row(&md, "Cold start to first frame");
    assert!(cold_row.contains("**PASS** (native hardware GPU)"));
    assert!(cold_row.contains("110.20 ms"));
    assert!(cold_row.contains("SHALE_BENCH_READY_FILE"));
    assert!(!cold_row.to_ascii_lowercase().contains("not yet measured"));

    let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
    assert!(rss_row.contains("**PASS** (native hardware GPU, empty window)"));
    assert!(rss_row.contains("RSS p50 46.50 MiB"));
    assert!(rss_row.contains("PSS p50 41.2 MiB"));
    assert!(!rss_row.to_ascii_lowercase().contains("not yet measured"));
    assert!(md.contains("PSS was captured on this host (PSS p50 41.2 MiB)"));
}

#[test]
fn format_ci_markdown_preserves_unmeasured_status_when_app_gates_skipped() {
    let gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "isolated `shale` launch to `SHALE_BENCH_READY_FILE`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 150 ms".to_owned(),
            budget_limit: 150.0,
            stats: None,
            status: GateStatus::Skipped,
            notes: "not enabled; pass `--app-gates`".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "settled `shale` full process-tree VmRSS/PSS".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 50 MiB".to_owned(),
            budget_limit: 50.0,
            stats: None,
            status: GateStatus::Skipped,
            notes: "not enabled; pass `--app-gates`".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "settled `shale` process-tree CPU% over idle window".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: None,
            status: GateStatus::Skipped,
            notes: "not enabled; pass `--app-gates`".to_owned(),
        },
    ];

    let report = sample_report(
        sample_hardware("Ubuntu 24.04", "Lavapipe Software Vulkan; X11 (:99)"),
        gates,
    );
    let md = format_ci_markdown(&report);

    assert_section4_table_has_five_columns(&md);
    assert!(
        md.contains("## 1. Deterministic Headless CI Gates (Library & Storage Microbenchmarks)")
    );
    assert!(md.contains("## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets"));
    assert!(
        section4_row(&md, "Cold start to first frame")
            .contains("Not yet measured (`gate9a_cold_start_first_frame` skipped)")
    );
    assert!(
        section4_row(&md, "Idle full process-tree RSS / PSS")
            .contains("Not yet measured (`gate9b_idle_rss` skipped)")
    );
    assert!(
        section4_row(&md, "Idle CPU (background)")
            .contains("Not yet measured (`gate9c_idle_cpu` skipped)")
    );
}

#[test]
fn format_ci_markdown_reports_failed_unmeasured_and_incomplete_app_gates() {
    // 1. All app gates failed without producing samples (e.g. startup timeout).
    let unmeasured_fail_gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "2 isolated launches of `target/release/shale`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 150 ms".to_owned(),
            budget_limit: 150.0,
            stats: None,
            status: GateStatus::Fail,
            notes: "2/2 runs missed SHALE_BENCH_READY_FILE within 15000 ms".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "2 runs, full process tree after 5000 ms settle".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 50 MiB".to_owned(),
            budget_limit: 50.0,
            stats: None,
            status: GateStatus::Fail,
            notes:
                "incomplete idle RSS sampling (0/2 sampled; 2/2 runs missed SHALE_BENCH_READY_FILE)"
                    .to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "2 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: None,
            status: GateStatus::Fail,
            notes:
                "incomplete idle CPU sampling (0/2 sampled; 2/2 runs missed SHALE_BENCH_READY_FILE)"
                    .to_owned(),
        },
    ];

    let report_unmeasured = sample_report(
        sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
        unmeasured_fail_gates,
    );
    let md_unmeasured = format_ci_markdown(&report_unmeasured);
    assert_section4_table_has_five_columns(&md_unmeasured);
    assert!(md_unmeasured.contains("failed without verified measurements"));
    assert!(
        section4_row(&md_unmeasured, "Cold start to first frame")
            .contains("**FAIL** (unmeasured — 2/2 runs missed SHALE_BENCH_READY_FILE")
    );
    assert!(
        section4_row(&md_unmeasured, "Idle full process-tree RSS / PSS")
            .contains("PSS not yet measured")
    );

    // 2. Partial crash: Gate 9a passed, 9b & 9c recorded 1/2 samples and failed incomplete.
    let partial_gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "2 isolated launches of `target/release/shale`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 150 ms".to_owned(),
            budget_limit: 150.0,
            stats: Some(SummaryStats::from_samples(&[120.0, 130.0])),
            status: GateStatus::Pass,
            notes: "2/2 verified via SHALE_BENCH_READY_FILE (native hardware GPU)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "2 runs, full process tree after 5000 ms settle".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 50 MiB".to_owned(),
            budget_limit: 50.0,
            stats: Some(SummaryStats::single(48.0)),
            status: GateStatus::Fail,
            notes: "incomplete idle RSS sampling (1/2 runs survived settle window)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "2 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: Some(SummaryStats::single(0.3)),
            status: GateStatus::Fail,
            notes: "incomplete idle CPU sampling (1/2 runs survived idle CPU window)".to_owned(),
        },
    ];

    let report_partial = sample_report(
        sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
        partial_gates,
    );
    let md_partial = format_ci_markdown(&report_partial);
    assert_section4_table_has_five_columns(&md_partial);
    assert!(
        section4_row(&md_partial, "Cold start to first frame")
            .contains("**PASS** (native hardware GPU)")
    );
    assert!(
        section4_row(&md_partial, "Idle full process-tree RSS / PSS")
            .contains("**FAIL** (incomplete —")
    );
    assert!(section4_row(&md_partial, "Idle CPU (background)").contains("**FAIL** (incomplete —"));
    // Incomplete notes omit PSS even when it was sampled, so the host must not be blamed.
    assert!(!md_partial.contains("unavailable on host"));
    assert!(!md_partial.contains("PSS was unavailable"));
    assert!(md_partial.contains(
        "PSS remains **not yet measured** (not reported because idle RSS sampling was incomplete)"
    ));
}

#[test]
fn format_ci_markdown_does_not_claim_launches_when_required_app_gates_never_started() {
    let reason = "release binary not found; build `cargo build --release -p shale-app` or pass `--binary <path>`";
    let gates = [
        (GATE_COLD_START_ID, "ms"),
        (GATE_IDLE_RSS_ID, "MiB"),
        (GATE_IDLE_CPU_ID, "%"),
    ]
    .into_iter()
    .map(|(gate_id, unit)| GateMeasurement {
        gate_id: gate_id.to_owned(),
        title: gate_id.to_owned(),
        workload: "app runtime gate".to_owned(),
        unit: unit.to_owned(),
        budget_label: "budget".to_owned(),
        budget_limit: 1.0,
        stats: None,
        status: GateStatus::Fail,
        notes: reason.to_owned(),
    })
    .collect();
    let md = format_ci_markdown(&sample_report(
        sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
        gates,
    ));

    assert_section4_table_has_five_columns(&md);
    assert!(!md.to_ascii_lowercase().contains("attempted"));
    assert!(!md.contains("using isolated blank profiles"));
    assert!(md.contains("enabled but **failed without verified measurements**"));
    let cold_row = section4_row(&md, "Cold start to first frame");
    assert!(cold_row.contains("**FAIL** (unmeasured — release binary not found"));
    assert!(!cold_row.contains("SHALE_BENCH_READY_FILE"));
}

#[test]
fn format_ci_markdown_separates_idle_cpu_ci_pass_from_missed_desktop_target() {
    // (samples, desktop target met): between the limits, median-only below, fully below.
    for (samples, desktop_met) in [
        ([1.5, 1.5, 3.0], false),
        ([0.5, 0.5, 3.0], false),
        ([0.2, 0.3, 0.4], true),
    ] {
        let stats = SummaryStats::from_samples(&samples);
        let gate = GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "3 runs".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: Some(stats),
            status: GateMeasurement::evaluate_p50_and_p95(stats.p50, 2.0, stats.p95, 5.0),
            notes: "3/3 runs sampled (hardware target: < 1.0% / ~0%)".to_owned(),
        };
        assert_eq!(gate.status, GateStatus::Pass);
        let md = format_ci_markdown(&sample_report(
            sample_hardware("macOS 26.6.2", "Apple M1 Max (Metal)"),
            vec![gate],
        ));
        assert_section4_table_has_five_columns(&md);
        let row = section4_row(&md, "Idle CPU (background)");
        assert!(row.contains("against CI budget `p50 < 2.0% & p95 < 5.0%`"));
        let verdict = if desktop_met { "met" } else { "**not met**" };
        assert!(
            row.contains(&format!("desktop target `< 1.0%`: {verdict} (p95")),
            "{row}"
        );
    }
}

#[test]
fn format_ci_markdown_distinguishes_software_rasterizer_app_gates_from_hardware_gpu() {
    let gates = vec![
        GateMeasurement {
            gate_id: GATE_COLD_START_ID.to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "5 isolated launches of `target/release/shale`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: "p50 < 2000 ms".to_owned(),
            budget_limit: 2000.0,
            stats: Some(SummaryStats::from_samples(&[
                580.0, 600.0, 616.74, 650.0, 740.64,
            ])),
            status: GateStatus::Pass,
            notes: "5/5 verified via SHALE_BENCH_READY_FILE (Xvfb/Lavapipe software Vulkan CI ceiling; hardware desktop target: p50 < 150 ms)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_RSS_ID.to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "5 runs, full process tree after 5000 ms settle".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: "p50 < 250 MiB".to_owned(),
            budget_limit: 250.0,
            stats: Some(SummaryStats::from_samples(&[
                174.1, 174.5, 174.7, 174.8, 174.83,
            ])),
            status: GateStatus::Pass,
            notes: "5/5 runs sampled; PSS p50 153.9 MiB; settled 5000 ms (Xvfb/Lavapipe software Vulkan CI ceiling includes Mesa/LLVM software-GPU pages; hardware desktop target: p50 < 50 MiB)".to_owned(),
        },
        GateMeasurement {
            gate_id: GATE_IDLE_CPU_ID.to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "5 runs, 2000 ms idle window after 5000 ms settle".to_owned(),
            unit: "%".to_owned(),
            budget_label: "p50 < 2.0% & p95 < 5.0%".to_owned(),
            budget_limit: 5.0,
            stats: Some(SummaryStats::from_samples(&[0.2, 0.3, 0.4, 0.5, 0.6])),
            status: GateStatus::Pass,
            notes: "5/5 runs sampled over 2000 ms idle window after 5000 ms settle (hardware target: < 1.0% / ~0%)".to_owned(),
        },
    ];

    let report = sample_report(
        sample_hardware("Ubuntu 24.04", "Lavapipe Software Vulkan; X11 (:99)"),
        gates,
    );
    let md = format_ci_markdown(&report);

    assert_section4_table_has_five_columns(&md);
    let cold_row = section4_row(&md, "Cold start to first frame");
    assert!(
        cold_row
            .contains("**PASS** (software rasterizer CI ceiling; hardware GPU not yet measured)")
    );
    assert!(cold_row.contains("616.74 ms"));

    let rss_row = section4_row(&md, "Idle full process-tree RSS / PSS");
    assert!(rss_row.contains(
        "**PASS** (software rasterizer CI ceiling, empty window; hardware GPU not yet measured)"
    ));
    assert!(rss_row.contains("PSS p50 153.9 MiB"));

    let cpu_row = section4_row(&md, "Idle CPU (background)");
    assert!(cpu_row.contains("**PASS** (software rasterizer CI) against CI budget"));
    assert!(cpu_row.contains("desktop target `< 1.0%`: not yet measured on hardware GPU"));
}

#[test]
fn default_ui_sample_counts_are_at_least_200() {
    let config = CiRunConfig::default();
    assert!(config.ui_scroll_steps >= 200);
    assert!(config.ui_token_samples >= 200);
    assert!(config.ui_keystroke_samples >= 200);
}

#[test]
fn format_ci_markdown_omits_p95_for_buckets_without_a_p95_limit() {
    let mut report = sample_report(
        sample_hardware("Ubuntu 24.04", "Lavapipe Software Vulkan; X11 (:99)"),
        Vec::new(),
    );
    report.latency_buckets = vec![
        crate::budgets::LatencyBucket::new("gate8a", "wheel scroll", &[2.0; 200], 12.0, Some(25.0)),
        crate::budgets::LatencyBucket::new("gate8a", "cold jumps", &[15.0; 22], 25.0, None),
    ];
    let md = format_ci_markdown(&report);
    let scroll_row = md
        .lines()
        .find(|line| line.contains(" | wheel scroll | "))
        .expect("wheel scroll bucket row present");
    assert!(scroll_row.contains("| 2.000 ms | 2.000 ms | 2.000 ms |"));
    let jumps_row = md
        .lines()
        .find(|line| line.contains(" | cold jumps | "))
        .expect("cold jumps bucket row present");
    assert!(jumps_row.contains("| 15.000 ms | — | 15.000 ms |"));
}
