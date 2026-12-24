use super::*;

#[tokio::test]
async fn ci_suite_executes_all_gates_and_formats_honest_reports() {
    let dir = TempDir::new().expect("tempdir");
    let fake_release_bin = dir.path().join("shale-mock-bin");
    // 1.5 MB dummy binary (< 30 MB budget)
    fs::write(&fake_release_bin, vec![0x7Fu8; 1_500_000]).expect("write mock binary");

    let mut cfg = CiRunConfig::default().with_message_scale(1_200);
    cfg.arena_tps = 160.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 60;
    cfg.binary_path = Some(fake_release_bin);
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));
    if cfg!(debug_assertions) {
        // This integration test validates end-to-end gate execution and report formatting
        // under parallel `cargo test` debug runs on shared CI runners; strict release budgets
        // are enforced by the dedicated `--release` Performance & Size Gates CI job.
        cfg.budgets.tree_load_10k_p50_ms *= 10.0;
        cfg.budgets.tree_switch_d1000_p50_ms *= 20.0;
        cfg.budgets.fts5_100k_p50_ms *= 10.0;
        cfg.budgets.fts5_100k_p95_ms *= 10.0;
        cfg.budgets.arena_flush_cpu_p95_ms *= 25.0;
        cfg.budgets.knowledge_1k_p50_ms *= 10.0;
        cfg.budgets.knowledge_1k_p95_ms *= 10.0;
        // `CiBudgets` has no ceilings for unoptimized builds, so this test sets its own.
        cfg.budgets.scroll_10k_headless_p50_ms = 1_400.0;
        cfg.budgets.scroll_10k_headless_p95_ms = 2_000.0;
        cfg.budgets.token_to_pixels_p50_ms = 800.0;
        cfg.budgets.token_to_pixels_p95_ms = 1_200.0;
        cfg.budgets.keystroke_to_glyph_p50_ms = 800.0;
        cfg.budgets.keystroke_to_glyph_p95_ms = 1_200.0;
    }

    let report = run_ci_suite(&cfg).await.expect("run ci suite");
    assert_eq!(report.gates.len(), 14);
    for expected_id in [
        "gate7_knowledge_hybrid_search",
        "gate8a_scroll_10k_frame_pacing",
        "gate8b_token_to_pixels",
        "gate8c_keystroke_to_glyph",
        "gate9a_cold_start_first_frame",
        "gate9b_idle_rss",
        "gate9c_idle_cpu",
        "gate10_html_export",
    ] {
        assert!(
            report.gates.iter().any(|g| g.gate_id == expected_id),
            "expected {expected_id} in CI suite report"
        );
    }

    for gate in &report.gates {
        if gate.gate_id.starts_with("gate9") {
            assert_eq!(
                gate.status,
                GateStatus::Skipped,
                "gate {} should be skipped when enable_app_gates is false",
                gate.gate_id
            );
        } else {
            assert_eq!(
                gate.status,
                GateStatus::Pass,
                "gate {} failed ({gate:?})",
                gate.gate_id
            );
        }
    }
    assert!(!report.has_failures());

    // Verify Gate 2 enforces both p50 and p95 in its budget label.
    let gate2 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate2_sqlite_fts5")
        .expect("gate 2 present");
    assert!(
        gate2.budget_label.contains("p50") && gate2.budget_label.contains("p95"),
        "expected Gate 2 to disclose both p50 and p95 budgets, got: {}",
        gate2.budget_label
    );

    // Verify Gate 5 reports explicit headroom tracking.
    let gate5 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate5_release_binary_size")
        .expect("gate 5 present");
    assert!(
        gate5.notes.contains("headroom"),
        "expected Gate 5 notes to track binary headroom, got: {}",
        gate5.notes
    );

    // Verify Gate 3 uses consistent MiB units, headless scope labels, and isolated child-process RSS delta.
    let gate3 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate3_working_set_rss")
        .expect("gate 3 present");
    assert_eq!(gate3.title, "Store Working-Set RSS (Headless)");
    assert_eq!(gate3.unit, "MiB");
    assert_eq!(gate3.budget_label, "< 250 MiB");
    assert!(
        gate3.workload.contains("Store::load_tree"),
        "expected Gate 3 workload to disclose headless Store::load_tree scope, got: {}",
        gate3.workload
    );
    assert!(
        gate3.notes.contains("isolated child process"),
        "expected Gate 3 to execute in isolated child process, got: {}",
        gate3.notes
    );
    assert!(
        gate3.notes.contains("not full GUI app RAM"),
        "expected Gate 3 notes to distinguish library RSS from full GUI RAM, got: {}",
        gate3.notes
    );
    assert!(
        !gate3.notes.contains("working-set delta +0.0 MiB"),
        "expected positive working-set RSS delta without Gate 2 carryover, got: {}",
        gate3.notes
    );

    // Verify Gate 4 genuinely coalesced bursts, parsed Markdown blocks, and labels dropped tokens honestly.
    let gate4 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate4_arena_4way_sse")
        .expect("gate 4 present");
    assert_eq!(
        gate4.title,
        "4-Way Arena Flush CPU, Tokens Dropped (Headless)"
    );
    assert!(
        gate4.budget_label.contains("0 dropped tokens"),
        "expected Gate 4 budget label to specify dropped tokens, got: {}",
        gate4.budget_label
    );
    assert!(
        gate4
            .notes
            .contains("does not measure token-to-pixel or dropped frames"),
        "expected Gate 4 notes to clarify it does not measure token-to-pixel or dropped frames, got: {}",
        gate4.notes
    );
    assert!(report.arena_detail.total_flushes < report.arena_detail.total_tokens_received);
    assert!(report.arena_detail.total_markdown_blocks_parsed > 0);

    let md = format_ci_markdown(&report);
    assert!(md.contains("# Shale Performance Benchmarks"));
    assert!(md.contains("Host & Build Environment Disclosure"));
    assert!(md.contains("Measurement Scope:"));
    assert!(md.contains("Deterministic Headless CI Gates"));
    assert!(md.contains("Store Working-Set RSS (Headless)"));
    assert!(md.contains("4-Way Arena Flush CPU, Tokens Dropped (Headless)"));
    assert!(md.contains("Methodology & Scope Notes"));
    assert!(md.contains("Knowledge Base Hybrid Search"));
    assert!(md.contains("10k Scroll Frame Pacing"));
    assert!(md.contains("Stream Delta Apply + CPU Paint Proxy"));
    assert!(md.contains("Key Input + CPU Paint Proxy"));
    assert!(md.contains("Every enforced bucket must meet its ceilings"));
    let bucket_table = md
        .split("### Latency by Workload Bucket")
        .nth(1)
        .expect("bucket table");
    for bucket in [
        "common words",
        "selective",
        "no hit",
        "phrase and prefix",
        "long pasted text",
        "non-ASCII",
        "continuous wheel scroll",
        "jump to top, cold rows and tail",
        "new reply",
        "20 KB reply, open code fence",
        "50 KB reply, open code fence",
        "empty composer",
        "4 KB draft",
    ] {
        assert!(
            bucket_table.contains(&format!(" | {bucket} | ")),
            "{bucket} is missing"
        );
    }
    assert!(md.contains("Idle CPU (Background)"));
    assert!(md.contains("Local Knowledge Base Indexing & Hybrid Search Telemetry"));
    assert!(md.contains("docs/sec"));
    assert!(md.contains("Unmeasured Full-GUI Desktop & Cross-Application Targets"));
    assert!(md.contains("Not yet measured"));
    assert!(md.contains("Run `shale-bench compare` on target hardware"));
    assert!(
        !md.to_ascii_lowercase().contains("120 fps"),
        "generated BENCHMARKS.md must not claim unmeasured 120 FPS"
    );

    let csv = format_ci_csv(&report);
    assert_eq!(csv.lines().count(), 15); // header + 14 gates
    assert!(csv.contains("gate7_knowledge_hybrid_search"));
    assert!(csv.contains("gate8a_scroll_10k_frame_pacing"));
    assert!(csv.contains("gate8b_token_to_pixels"));
    assert!(csv.contains("gate8c_keystroke_to_glyph"));
    assert!(csv.contains("gate9a_cold_start_first_frame"));
    assert!(csv.contains("gate9b_idle_rss"));
    assert!(csv.contains("gate9c_idle_cpu"));

    assert_published_docs_cover_every_gate(&report);
}

fn read_repo_doc(rel_path: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel_path);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {rel_path}: {err}"))
        .replace("\r\n", "\n")
}

/// Returns every gate count a document states, such as `13` in "13-gate CI", "runs 13 gates"
/// and "all 13 CI gates".
fn stated_gate_counts(doc: &str) -> Vec<usize> {
    let words: Vec<&str> = doc
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut counts = Vec::new();
    for (ix, word) in words.iter().enumerate() {
        // Up to three words may sit between the number and "gates" ("7 deterministic headless CI").
        let Ok(count) = word.parse::<usize>() else {
            continue;
        };
        let follows = &words[ix + 1..words.len().min(ix + 5)];
        let is_total = follows.first() == Some(&"gate")
            || follows.first() == Some(&"gates")
            || (ix > 0 && words[ix - 1] == "all" && follows.contains(&"gates"));
        if is_total {
            counts.push(count);
        }
    }
    counts
}

fn assert_published_docs_cover_every_gate(report: &shale_bench::CiSuiteReport) {
    let readme = read_repo_doc("README.md");
    let benchmarks = read_repo_doc("BENCHMARKS.md");
    for (name, doc) in [("README.md", &readme), ("BENCHMARKS.md", &benchmarks)] {
        let counts = stated_gate_counts(doc);
        assert!(!counts.is_empty(), "{name} must state the gate count");
        assert!(
            counts.iter().all(|count| *count == report.gates.len()),
            "{name} states gate counts {counts:?}, but `shale-bench ci` runs {} gates",
            report.gates.len()
        );
        assert!(
            doc.lines()
                .filter(|line| line.contains("shale-bench") && line.contains(" ci "))
                .filter(|line| line.contains("--fail-on-budget"))
                .all(|line| line.contains("--app-gates")),
            "{name} must pass --app-gates, otherwise gates 9a-9c are skipped"
        );
    }

    // `gate_id` is the sixth column, and no column before it can contain a quoted comma.
    let published_csv = read_repo_doc("benchmarks/ci_results.csv");
    let published_ids: Vec<&str> = published_csv
        .lines()
        .skip(1)
        .filter_map(|row| row.split(',').nth(5))
        .collect();
    let report_ids: Vec<&str> = report.gates.iter().map(|g| g.gate_id.as_str()).collect();
    assert_eq!(published_ids, report_ids);

    let section_1 = benchmarks
        .split("\n## ")
        .find(|section| section.starts_with("1. "))
        .expect("BENCHMARKS.md section 1");
    let published_rows = section_1
        .lines()
        .filter(|line| line.starts_with("| **"))
        .count();
    assert_eq!(published_rows, report.gates.len());
}

#[test]
fn stated_gate_counts_finds_totals_only() {
    assert_eq!(
        stated_gate_counts(
            "Reproduce all 7 deterministic headless CI gates, the 13-gate CI, and gates 8a and 9."
        ),
        [7, 13]
    );
}

#[test]
fn readme_gallery_caption_matches_the_builtin_presets() {
    use shale_providers::presets::{PresetCategory, builtin_provider_presets, presets_by_category};

    let total = builtin_provider_presets().len();
    let local = presets_by_category(PresetCategory::Local).len();
    let readme = read_repo_doc("README.md");
    assert!(readme.contains(&format!("{total} Provider Presets")));
    assert!(readme.contains(&format!("{local} local runtimes")));
    assert!(readme.contains(&format!("({} cloud + {local} local)", total - local)));
}

#[test]
fn knowledge_corpus_1000_docs_is_deterministic_multiformat_and_cleaned_up() {
    let dir_a = TempDir::new().expect("tempdir a");
    let dir_b = TempDir::new().expect("tempdir b");
    let root_a = dir_a.path().join("corpus");
    let root_b = dir_b.path().join("corpus");

    let summary_a = generate_knowledge_corpus(&root_a, DEFAULT_SEED, DEFAULT_KNOWLEDGE_DOC_COUNT)
        .expect("generate 1,000 docs (run A)");
    let summary_b = generate_knowledge_corpus(&root_b, DEFAULT_SEED, DEFAULT_KNOWLEDGE_DOC_COUNT)
        .expect("generate 1,000 docs (run B)");

    assert_eq!(summary_a, summary_b);
    assert_eq!(summary_a.total_docs, 1_000);
    assert_eq!(
        summary_a.markdown_docs
            + summary_a.rust_docs
            + summary_a.typescript_docs
            + summary_a.plaintext_docs,
        1_000
    );
    assert_eq!(summary_a.markdown_docs, 300);
    assert_eq!(summary_a.rust_docs, 300);
    assert_eq!(summary_a.typescript_docs, 200);
    assert_eq!(summary_a.plaintext_docs, 200);
    assert!(summary_a.total_bytes > 1_000_000);
    assert!(summary_a.total_lines > 30_000);

    // Verify clean temp dir removal on drop.
    drop(dir_a);
    assert!(
        !root_a.exists(),
        "temporary knowledge corpus should be deleted cleanly on TempDir drop"
    );
}

#[test]
fn gate7_knowledge_base_1000_docs_passes_budget_and_enforces_failure_limit() {
    // 1. Full 1,000-document hybrid search Gate 7 run against p50 < 200 ms budget.
    let pass_cfg = KnowledgeBenchConfig::default();
    let (pass_gate, pass_detail) =
        run_knowledge_gate(&pass_cfg).expect("Gate 7 1,000-doc benchmark");

    assert_eq!(pass_gate.gate_id, "gate7_knowledge_hybrid_search");
    assert_eq!(pass_detail.doc_count, 1_000);
    assert_eq!(pass_detail.files_indexed, 1_000);
    assert!(pass_detail.chunks_written >= 1_000);
    assert!(pass_detail.index_elapsed_ms > 0.0);
    assert!(pass_detail.index_docs_per_sec > 0.0);
    assert_eq!(
        pass_detail.query_count,
        DEFAULT_KNOWLEDGE_BENCH_QUERIES.len()
    );
    assert_eq!(pass_detail.query_count, 30);
    assert!(
        pass_detail.queries_with_hits >= 25,
        "expected most of the 30 hybrid queries to return cited passages, got {}/{}",
        pass_detail.queries_with_hits,
        pass_detail.query_count
    );
    assert!(pass_detail.total_passages_returned >= pass_detail.queries_with_hits);

    let stats = pass_gate.stats.expect("Gate 7 query latency stats");
    assert_eq!(stats.count, 30);
    assert!(
        stats.p50 < 200.0,
        "Gate 7 p50 latency ({:.3} ms) exceeded 200 ms budget",
        stats.p50
    );
    assert_eq!(
        pass_gate.status,
        GateStatus::Pass,
        "Gate 7 failed unexpectedly: {}",
        pass_gate.notes
    );
    assert!(pass_gate.notes.contains("docs/s"));
    assert!(pass_gate.notes.contains("ms"));

    // 2. Budget failure enforcement: a p50 failure must fail Gate 7 while still reporting
    //    both p50 and p95 in `budget_label` and `budget_p95_ms` in `budget_limit`.
    let fail_p50_cfg = KnowledgeBenchConfig {
        seed: DEFAULT_SEED,
        doc_count: 40,
        top_k: 5,
        budget_p50_ms: 0.000_1,
        budget_p95_ms: 250.0,
    };
    let (fail_p50_gate, _) = run_knowledge_gate(&fail_p50_cfg).expect("Gate 7 p50 failure check");
    assert_eq!(fail_p50_gate.status, GateStatus::Fail);
    assert!(fail_p50_gate.status.is_failure());
    assert_eq!(fail_p50_gate.budget_label, "p50 < 0.0 ms & p95 < 250.0 ms");
    assert!((fail_p50_gate.budget_limit - 250.0).abs() < f64::EPSILON);

    // 3. Tail latency enforcement: a p95-only failure must also fail Gate 7.
    let fail_p95_cfg = KnowledgeBenchConfig {
        seed: DEFAULT_SEED,
        doc_count: 40,
        top_k: 5,
        budget_p50_ms: 5_000.0,
        budget_p95_ms: 0.000_1,
    };
    let (fail_p95_gate, _) = run_knowledge_gate(&fail_p95_cfg).expect("Gate 7 p95 failure check");
    assert_eq!(fail_p95_gate.status, GateStatus::Fail);
    assert_eq!(fail_p95_gate.budget_label, "p50 < 5000.0 ms & p95 < 0.0 ms");
    assert!((fail_p95_gate.budget_limit - 0.000_1).abs() < f64::EPSILON);
}

#[tokio::test]
async fn ci_suite_reports_failure_when_gate7_exceeds_budget() {
    let mut cfg = CiRunConfig::default().with_message_scale(400);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 30;
    cfg.knowledge_docs = 40;
    cfg.budgets.knowledge_1k_p50_ms = 0.000_1;
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));

    let report = run_ci_suite(&cfg)
        .await
        .expect("run ci suite with tight gate 7 budget");
    assert_eq!(report.gates.len(), 14);
    let gate7 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate7_knowledge_hybrid_search")
        .expect("gate 7 present");
    assert_eq!(gate7.status, GateStatus::Fail);
    assert!(
        report.has_failures(),
        "CiSuiteReport::has_failures() must return true when Gate 7 fails (--fail-on-budget)"
    );
}

#[test]
fn readme_and_benchmarks_disclose_headless_scope_and_unmeasured_gui_metrics() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let readme = fs::read_to_string(repo_root.join("README.md")).expect("read README.md");
    let benchmarks =
        fs::read_to_string(repo_root.join("BENCHMARKS.md")).expect("read BENCHMARKS.md");

    for (name, doc) in [("README.md", &readme), ("BENCHMARKS.md", &benchmarks)] {
        assert!(
            !doc.to_ascii_lowercase().contains("120 fps"),
            "{name} must not claim unmeasured 120 FPS"
        );
        assert!(
            doc.contains("Store Working-Set RSS (Headless)"),
            "{name} must label Gate 3 as headless store working-set RSS"
        );
        assert!(
            doc.contains("4-Way Arena Flush CPU, Tokens Dropped (Headless)"),
            "{name} must label Gate 4 as headless Arena flush CPU and dropped tokens"
        );
        assert!(
            doc.contains("not yet measured"),
            "{name} must explicitly disclose unmeasured full-GUI metrics"
        );
        assert!(
            doc.contains("Lavapipe"),
            "{name} must disclose the Lavapipe software-Vulkan VM host"
        );
    }

    assert!(
        readme.contains("Measurement scope:"),
        "README.md must include an explicit measurement scope note under the benchmark table"
    );
    assert!(
        benchmarks.contains("Methodology & Scope Notes"),
        "BENCHMARKS.md must include Methodology & Scope Notes"
    );
    assert!(
        benchmarks.contains("Unmeasured Full-GUI Desktop & Cross-Application Targets"),
        "BENCHMARKS.md must separate unmeasured full-GUI targets in Section 4"
    );
}

#[tokio::test]
async fn fts5_gate_enforces_p95_budget_failure() {
    let mut cfg = CiRunConfig::default().with_message_scale(400);
    cfg.arena_tps = 300.0;
    cfg.arena_ttft_ms = 10;
    cfg.arena_tokens_per_column = 30;
    cfg.knowledge_docs = 40;
    cfg.budgets.fts5_100k_p50_ms = 5_000.0;
    cfg.budgets.fts5_100k_p95_ms = 0.000_1;
    cfg.bench_binary_path = Some(PathBuf::from(env!("CARGO_BIN_EXE_shale-bench")));

    let report = run_ci_suite(&cfg)
        .await
        .expect("run ci suite with tight FTS5 p95 budget");
    let gate2 = report
        .gates
        .iter()
        .find(|g| g.gate_id == "gate2_sqlite_fts5")
        .expect("gate 2 present");
    assert_eq!(
        gate2.status,
        GateStatus::Fail,
        "Gate 2 must fail when p95 exceeds budget even if p50 passes"
    );
    assert!(report.has_failures());
}

#[test]
fn skipped_ui_gates_are_reported_but_not_measured() {
    let cfg = CiRunConfig {
        skip_ui_gates: true,
        ..Default::default()
    };
    let report = bench_headless_ui_gates(&cfg).expect("skip headless UI gates");
    assert_eq!(report.gates.len(), 3);
    assert!(report.buckets.is_empty());
    for gate in &report.gates {
        assert_eq!(gate.status, GateStatus::Skipped, "{}", gate.gate_id);
        assert!(gate.stats.is_none());
    }
}

#[test]
fn headless_ui_gates_measure_scroll_token_and_keystroke_and_enforce_p95() {
    let mut cfg = CiRunConfig {
        ui_scroll_steps: 8,
        ui_token_samples: 8,
        ui_keystroke_samples: 8,
        ui_scroll_rows: 0,
        latency_passes: 2,
        ..Default::default()
    };

    let gates = bench_headless_ui_gates(&cfg)
        .expect("run headless UI gates")
        .gates;
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0].gate_id, "gate8a_scroll_10k_frame_pacing");
    assert_eq!(gates[1].gate_id, "gate8b_token_to_pixels");
    assert_eq!(gates[2].gate_id, "gate8c_keystroke_to_glyph");

    for gate in &gates {
        let stats = gate
            .stats
            .expect("headless UI gate must produce real latency samples");
        assert_eq!(stats.count, 8);
        assert!(stats.p50 > 0.0 && stats.p95 >= stats.p50);
        assert!(
            gate.notes.contains("headless GPUI"),
            "gate {} must disclose headless GPUI proxy caveat: {}",
            gate.gate_id,
            gate.notes
        );
    }

    // Tightening p95 budgets to an impossible ceiling must fail all 3 gates.
    cfg.budgets.scroll_10k_headless_p50_ms = 10_000.0;
    cfg.budgets.scroll_10k_headless_p95_ms = 0.000_1;
    cfg.budgets.token_to_pixels_p50_ms = 10_000.0;
    cfg.budgets.token_to_pixels_p95_ms = 0.000_1;
    cfg.budgets.keystroke_to_glyph_p50_ms = 10_000.0;
    cfg.budgets.keystroke_to_glyph_p95_ms = 0.000_1;

    cfg.latency_passes = 1;
    let fail_gates = bench_headless_ui_gates(&cfg)
        .expect("run tight headless UI gates")
        .gates;
    for gate in &fail_gates {
        assert_eq!(
            gate.status,
            GateStatus::Fail,
            "gate {} must fail when p95 exceeds budget",
            gate.gate_id
        );
    }
}

#[cfg(target_os = "windows")]
const MOCK_APP_STARTUP_TIMEOUT_MS: u64 = 20_000;
#[cfg(not(target_os = "windows"))]
const MOCK_APP_STARTUP_TIMEOUT_MS: u64 = 5_000;

const FLAKY_MOCK_COUNTER_FILENAME: &str = "run_count.txt";

fn windows_ready_mock_cmd_script() -> &'static str {
    "@echo off\r\n\
     if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
     ping -n 31 127.0.0.1 >nul\r\n"
}

fn windows_flaky_mock_cmd_script() -> &'static str {
    "@echo off\r\n\
     if exist \"%~dp0run_count.txt\" goto crash_after_ready\r\n\
     echo seen>\"%~dp0run_count.txt\"\r\n\
     if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
     ping -n 31 127.0.0.1 >nul\r\n\
     exit /b 0\r\n\
     :crash_after_ready\r\n\
     if defined SHALE_BENCH_READY_FILE echo ready>\"%SHALE_BENCH_READY_FILE%\"\r\n\
     exit /b 0\r\n"
}

#[cfg(target_os = "windows")]
fn windows_cmd_exe() -> PathBuf {
    std::env::var_os("ComSpec")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("cmd.exe"))
}

fn write_partial_crash_mock(dir: &std::path::Path) -> (PathBuf, Vec<String>, PathBuf) {
    let counter_file = dir.join(FLAKY_MOCK_COUNTER_FILENAME);

    #[cfg(not(target_os = "windows"))]
    let (binary, extra_args) = {
        let script = dir.join("mock_flaky.py");
        fs::write(
            &script,
            r#"import os, sys, time
counter_path = sys.argv[1]
count = 0
if os.path.exists(counter_path):
    with open(counter_path, "r", encoding="utf-8") as f:
        count = int(f.read().strip() or "0")
count += 1
with open(counter_path, "w", encoding="utf-8") as f:
    f.write(str(count))
rf = os.environ.get("SHALE_BENCH_READY_FILE")
if rf:
    with open(rf, "w", encoding="utf-8") as f:
        f.write("ready\n")
if count == 1:
    time.sleep(10)
"#,
        )
        .expect("write mock flaky script");
        (
            PathBuf::from("python3"),
            vec![
                script.to_string_lossy().into_owned(),
                counter_file.to_string_lossy().into_owned(),
            ],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = {
        let script = dir.join("mock_flaky.cmd");
        fs::write(&script, windows_flaky_mock_cmd_script()).expect("write mock flaky cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    };

    (binary, extra_args, counter_file)
}

fn assert_partial_crash_after_ready_in_dir(mock_dir: &std::path::Path) {
    let (binary, extra_args, counter_file) = write_partial_crash_mock(mock_dir);

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 250,
        idle_cpu_window_ms: 250,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args: extra_args.clone(),
        software_rasterizer: true,
        log_dir: None,
    };

    let budgets = CiBudgets {
        cold_start_headless_p50_ms: MOCK_APP_STARTUP_TIMEOUT_MS as f64,
        idle_rss_headless_p50_mib: 4_096.0,
        idle_cpu_p50_pct: 100.0,
        idle_cpu_p95_pct: 100.0,
        ..Default::default()
    };

    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with partial-crash mock binary");
    assert!(
        counter_file.is_file(),
        "first run must create sibling marker file at {}",
        counter_file.display()
    );
    assert_eq!(gates.len(), 3);
    assert_eq!(
        gates[0].status,
        GateStatus::Pass,
        "Gate 9a should pass when all runs reached SHALE_BENCH_READY_FILE: {}",
        gates[0].notes
    );
    assert_eq!(
        gates[0].stats.expect("Gate 9a stats").count,
        2,
        "Gate 9a must record both startup samples: {}",
        gates[0].notes
    );
    assert_eq!(
        gates[1].status,
        GateStatus::Fail,
        "Gate 9b must FAIL when only 1/2 runs survived settle window: {}",
        gates[1].notes
    );
    assert_eq!(
        gates[1].stats.expect("Gate 9b stats").count,
        1,
        "Gate 9b must record only 1 surviving sample: {}",
        gates[1].notes
    );
    assert!(
        gates[1].notes.contains("1/2"),
        "Gate 9b notes must report 1/2 surviving runs: {}",
        gates[1].notes
    );
    assert_eq!(
        gates[2].status,
        GateStatus::Fail,
        "Gate 9c must FAIL when only 1/2 runs survived idle CPU window: {}",
        gates[2].notes
    );
    assert_eq!(
        gates[2].stats.expect("Gate 9c stats").count,
        1,
        "Gate 9c must record only 1 surviving sample: {}",
        gates[2].notes
    );
    assert!(
        gates[2].notes.contains("1/2"),
        "Gate 9c notes must report 1/2 surviving runs: {}",
        gates[2].notes
    );

    for gate in &gates[1..] {
        assert!(
            gate.notes.contains("; run 2 was ready after")
                && gate.notes.contains("then exited by itself"),
            "{} notes must name the launch that exited after readiness: {}",
            gate.gate_id,
            gate.notes
        );
    }

    // Directly verify that once the sibling marker exists, a subsequent run writes
    // SHALE_BENCH_READY_FILE and exits immediately instead of entering the keep-alive sleep.
    let ready_file = mock_dir.join("ready_after_marker.flag");
    let mut child = std::process::Command::new(&binary)
        .args(&extra_args)
        .env("SHALE_BENCH_READY_FILE", &ready_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn second mock run after marker exists");

    #[cfg(target_os = "windows")]
    let immediate_exit_budget = Duration::from_secs(15);
    #[cfg(not(target_os = "windows"))]
    let immediate_exit_budget = Duration::from_secs(5);

    let t0 = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll mock child exit") {
            break status;
        }
        if t0.elapsed() >= immediate_exit_budget {
            shale_bench::terminate_process_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "mock did not exit immediately after readiness when marker {} existed (exceeded {:.1}s)",
                counter_file.display(),
                immediate_exit_budget.as_secs_f64()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        status.success(),
        "second mock run should exit cleanly after readiness, got status {status}"
    );
    assert!(
        ready_file.is_file(),
        "second mock run must still write SHALE_BENCH_READY_FILE before exiting"
    );
}

#[test]
fn app_runtime_gates_measure_cold_start_idle_rss_and_idle_cpu_with_mock_binary() {
    let dir = TempDir::new().expect("tempdir");

    #[cfg(not(target_os = "windows"))]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_shale.py");
        fs::write(
            &script,
            r#"import os, time
rf = os.environ.get("SHALE_BENCH_READY_FILE")
if rf:
    with open(rf, "w", encoding="utf-8") as f:
        f.write("ready\n")
time.sleep(10)
"#,
        )
        .expect("write mock python script");
        (
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_shale.cmd");
        fs::write(&script, windows_ready_mock_cmd_script()).expect("write mock cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    };

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 150,
        idle_cpu_window_ms: 350,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
        log_dir: None,
    };

    let mut budgets = CiBudgets {
        cold_start_headless_p50_ms: MOCK_APP_STARTUP_TIMEOUT_MS as f64,
        idle_rss_headless_p50_mib: 512.0,
        idle_cpu_p50_pct: 25.0,
        idle_cpu_p95_pct: 50.0,
        ..Default::default()
    };

    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with mock binary");
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0].gate_id, "gate9a_cold_start_first_frame");
    assert_eq!(gates[1].gate_id, "gate9b_idle_rss");
    assert_eq!(gates[2].gate_id, "gate9c_idle_cpu");

    for gate in &gates {
        assert_eq!(
            gate.status,
            GateStatus::Pass,
            "gate {} failed: {}",
            gate.gate_id,
            gate.notes
        );
        let stats = gate.stats.expect("app gate must have stats");
        assert_eq!(stats.count, 2);
    }
    assert!(gates[0].notes.contains("SHALE_BENCH_READY_FILE"));
    assert!(gates[0].notes.contains("Xvfb/Lavapipe"));
    assert!(gates[1].notes.contains("Mesa/LLVM"));

    // Tightening cold-start budget must fail Gate 9a.
    budgets.cold_start_headless_p50_ms = 0.000_1;
    let tight_gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run tight app runtime gates");
    assert_eq!(tight_gates[0].status, GateStatus::Fail);
}

#[test]
fn budget_docs_match_release_ci_proxy_ceilings_and_desktop_targets() {
    use shale_bench::budgets::{
        RELEASE_KEYSTROKE_TO_GLYPH_P50_MS, RELEASE_KEYSTROKE_TO_GLYPH_P95_MS,
        RELEASE_SCROLL_10K_HEADLESS_P50_MS, RELEASE_SCROLL_10K_HEADLESS_P95_MS,
        RELEASE_TOKEN_TO_PIXELS_P50_MS, RELEASE_TOKEN_TO_PIXELS_P95_MS,
    };

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let desktop = DesktopBudgets::default();

    let expected_scroll = format!(
        "`p50 < {:.1} ms`, `p95 < {:.1} ms` hardware; `p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy",
        desktop.scroll_frame_p50_ms,
        desktop.scroll_frame_p95_ms,
        RELEASE_SCROLL_10K_HEADLESS_P50_MS,
        RELEASE_SCROLL_10K_HEADLESS_P95_MS
    );
    let expected_token = format!(
        "`p95 < {:.1} ms` hardware; `p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy",
        desktop.token_to_pixels_p95_ms,
        RELEASE_TOKEN_TO_PIXELS_P50_MS,
        RELEASE_TOKEN_TO_PIXELS_P95_MS
    );
    let expected_keystroke = format!(
        "`p95 < {:.1} ms` hardware (`p50 < {:.1} ms`, `p95 < {:.1} ms` release headless CI proxy)",
        desktop.keystroke_to_glyph_p95_ms,
        RELEASE_KEYSTROKE_TO_GLYPH_P50_MS,
        RELEASE_KEYSTROKE_TO_GLYPH_P95_MS
    );

    for rel_path in ["AGENTS.md", "docs/ARCHITECTURE.md"] {
        let doc = fs::read_to_string(workspace_root.join(rel_path))
            .unwrap_or_else(|e| panic!("failed to read {rel_path}: {e}"));
        assert!(
            doc.contains(&expected_scroll),
            "{rel_path} must document scroll budgets: {expected_scroll}"
        );
        assert!(
            doc.contains(&expected_token),
            "{rel_path} must document token-to-pixels budgets: {expected_token}"
        );
        assert!(
            doc.contains(&expected_keystroke),
            "{rel_path} must document keystroke-to-glyph budgets: {expected_keystroke}"
        );
    }
}

#[test]
fn app_runtime_gates_fail_all_gates_on_startup_timeout_without_sleeping_settle() {
    #[cfg(not(target_os = "windows"))]
    let (_dir, binary, extra_args) = {
        let dir = TempDir::new().expect("tempdir");
        let script = dir.path().join("mock_hung.py");
        fs::write(&script, "import time\ntime.sleep(30)\n").expect("write mock hung script");
        (
            dir,
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = (
        PathBuf::from("ping"),
        vec!["-n".to_owned(), "31".to_owned(), "127.0.0.1".to_owned()],
    );

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 6_000,
        idle_cpu_window_ms: 6_000,
        startup_timeout_ms: 120,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
        log_dir: None,
    };

    let budgets = CiBudgets {
        cold_start_headless_p50_ms: 10_000.0,
        idle_rss_headless_p50_mib: 4_096.0,
        idle_cpu_p50_pct: 100.0,
        idle_cpu_p95_pct: 100.0,
        ..Default::default()
    };

    let t0 = std::time::Instant::now();
    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &DesktopBudgets::default())
            .expect("run app runtime gates with hung mock binary");
    let elapsed = t0.elapsed();

    assert!(
        elapsed.as_secs_f64() < 10.0,
        "timeout path must terminate immediately without waiting settle_ms + idle_cpu_window_ms (12s/run); took {:.2}s",
        elapsed.as_secs_f64()
    );
    assert_eq!(gates.len(), 3);
    for gate in &gates {
        assert_eq!(
            gate.status,
            GateStatus::Fail,
            "gate {} must FAIL when SHALE_BENCH_READY_FILE is missed, got notes: {}",
            gate.gate_id,
            gate.notes
        );
        assert!(
            gate.stats.is_none(),
            "gate {} must not record bogus samples on missed startup",
            gate.gate_id
        );
        assert!(
            gate.notes
                .contains("; run 1 was still running at the 120 ms timeout"),
            "gate {} must report that the app hung: {}",
            gate.gate_id,
            gate.notes
        );
    }
}

/// Builds a mock app that prints 45 numbered lines and a final error to stderr, then exits
/// with code 7 without writing `SHALE_BENCH_READY_FILE`.
fn write_early_exit_mock(dir: &std::path::Path) -> (PathBuf, Vec<String>) {
    #[cfg(not(target_os = "windows"))]
    {
        let script = dir.join("mock_early_exit.py");
        fs::write(
            &script,
            r#"import sys
print("mock stdout log line", flush=True)
for n in range(1, 46):
    print(f"startup line {n:02}", file=sys.stderr)
print("vulkan | init failed", file=sys.stderr)
sys.exit(7)
"#,
        )
        .expect("write mock early-exit script");
        (
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    }

    #[cfg(target_os = "windows")]
    {
        let script = dir.join("mock_early_exit.cmd");
        fs::write(
            &script,
            "@echo off\r\n\
             echo mock stdout log line\r\n\
             for /L %%n in (101,1,145) do echo startup line %%n 1>&2\r\n\
             echo vulkan ^| init failed 1>&2\r\n\
             exit 7\r\n",
        )
        .expect("write mock early-exit cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    }
}

#[test]
fn app_runtime_gates_report_exit_code_and_stderr_tail_when_the_app_exits_early() {
    let dir = TempDir::new().expect("tempdir");
    let (binary, extra_args) = write_early_exit_mock(dir.path());
    let log_dir = dir.path().join("logs");
    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 0,
        idle_cpu_window_ms: 250,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
        log_dir: Some(log_dir.clone()),
    };

    let gates = bench_app_runtime_gates_with_binary(
        &binary,
        &opts,
        &CiBudgets::default(),
        &DesktopBudgets::default(),
    )
    .expect("run app runtime gates with early-exit mock binary");

    for gate in &gates {
        assert_eq!(gate.status, GateStatus::Fail, "{}", gate.gate_id);
        // `ExitStatus` displays as "exit status: 7" on Unix and "exit code: 7" on Windows.
        assert!(
            gate.notes.contains("; run 2 exited after") && gate.notes.contains(": 7)"),
            "{} notes must contain the exit code: {}",
            gate.gate_id,
            gate.notes
        );
    }

    let cold_start_notes = &gates[0].notes;
    assert!(cold_start_notes.contains("2/2 runs missed SHALE_BENCH_READY_FILE"));
    assert!(
        cold_start_notes.contains("vulkan | init failed"),
        "cold start notes must quote the stderr tail: {cold_start_notes}"
    );
    assert_eq!(
        cold_start_notes.matches("startup line").count(),
        2 * 39,
        "each launch must quote its last 40 lines: {cold_start_notes}"
    );
    for gate in &gates[1..] {
        assert!(
            !gate.notes.contains("startup line"),
            "only the cold start gate should quote the output of a missed launch"
        );
    }

    for run in 1..=2 {
        let log = fs::read_to_string(log_dir.join(format!("run_{run}.log"))).expect("launch log");
        assert!(log.starts_with(&format!("# run {run} exited after")));
        assert!(log.contains("mock stdout log line"));
        assert_eq!(log.matches("startup line").count(), 45);
    }
}

/// Mock app whose first launch exits with code 3 before readiness, and whose later launches
/// signal readiness and then exit with code 9.
fn write_miss_then_crash_mock(dir: &std::path::Path) -> (PathBuf, Vec<String>) {
    #[cfg(not(target_os = "windows"))]
    {
        let script = dir.join("mock_miss_then_crash.py");
        fs::write(
            &script,
            r#"import os, sys
marker = os.path.join(os.path.dirname(os.path.abspath(__file__)), "first_launch_done")
if not os.path.exists(marker):
    open(marker, "w").close()
    sys.exit(3)
with open(os.environ["SHALE_BENCH_READY_FILE"], "w", encoding="utf-8") as f:
    f.write("ready\n")
print("crashed after ready", file=sys.stderr)
sys.exit(9)
"#,
        )
        .expect("write mock miss-then-crash script");
        (
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    }

    #[cfg(target_os = "windows")]
    {
        let script = dir.join("mock_miss_then_crash.cmd");
        fs::write(
            &script,
            "@echo off\r\n\
             if exist \"%~dp0first_launch_done\" goto ready\r\n\
             echo done> \"%~dp0first_launch_done\"\r\n\
             exit 3\r\n\
             :ready\r\n\
             echo ready> \"%SHALE_BENCH_READY_FILE%\"\r\n\
             echo crashed after ready 1>&2\r\n\
             exit 9\r\n",
        )
        .expect("write mock miss-then-crash cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    }
}

#[test]
fn app_runtime_gates_report_a_crash_after_ready_even_when_another_launch_was_missed() {
    let dir = TempDir::new().expect("tempdir");
    let (binary, extra_args) = write_miss_then_crash_mock(dir.path());
    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 250,
        idle_cpu_window_ms: 250,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: true,
        log_dir: None,
    };

    let gates = bench_app_runtime_gates_with_binary(
        &binary,
        &opts,
        &CiBudgets::default(),
        &DesktopBudgets::default(),
    )
    .expect("run app runtime gates with miss-then-crash mock binary");

    for gate in &gates[1..] {
        assert_eq!(gate.status, GateStatus::Fail, "{}", gate.gate_id);
        assert!(
            gate.notes.contains("; run 1 exited after") && gate.notes.contains(": 3)"),
            "{} notes must describe the missed launch: {}",
            gate.gate_id,
            gate.notes
        );
        assert!(
            gate.notes.contains("; run 2 was ready after") && gate.notes.contains(": 9)"),
            "{} notes must describe the crash after readiness: {}",
            gate.gate_id,
            gate.notes
        );
    }
    assert!(
        gates[1].notes.contains("crashed after ready"),
        "gate 9b must quote the output of the crash: {}",
        gates[1].notes
    );
}

#[test]
fn app_runtime_gates_fail_9b_and_9c_on_partial_crash_after_ready() {
    let dir = TempDir::new().expect("tempdir");
    assert_partial_crash_after_ready_in_dir(dir.path());
}

#[test]
fn app_runtime_gates_partial_crash_mock_handles_non_ascii_directory() {
    // Windows batch scripts are decoded with the console OEM code page (e.g. CP437),
    // so they must stay pure ASCII and reference sibling markers via `%~dp0` rather
    // than embedding UTF-8 directory paths.
    let ready_cmd = windows_ready_mock_cmd_script();
    let flaky_cmd = windows_flaky_mock_cmd_script();
    assert!(
        ready_cmd.is_ascii(),
        "Windows ready mock must be pure ASCII"
    );
    assert!(
        flaky_cmd.is_ascii(),
        "Windows flaky mock must be pure ASCII"
    );
    assert!(
        flaky_cmd.contains(&format!("%~dp0{FLAKY_MOCK_COUNTER_FILENAME}")),
        "Windows flaky mock must reference sibling marker via %~dp0"
    );

    let dir = TempDir::new().expect("tempdir");
    let non_ascii_dir = dir.path().join("Tést");
    fs::create_dir_all(&non_ascii_dir).expect("create non-ASCII mock directory");
    assert_partial_crash_after_ready_in_dir(&non_ascii_dir);
}

fn build_fixture_native_capture(passing: bool) -> shale_ui::NativeLatencyCapture {
    let keystroke_present: Vec<f64> = if passing {
        [6.4, 7.2, 7.9, 8.3, 9.1].repeat(4)
    } else {
        [21.5, 22.1, 23.8, 26.3, 24.0].repeat(4)
    };
    let continuous_intervals: Vec<f64> = if passing {
        vec![1_000.0 / 120.0; 120]
    } else {
        let mut intervals = vec![8.3; 120];
        intervals[2] = 18.9;
        intervals[4] = 25.1;
        intervals
    };

    let keystroke_samples: Vec<shale_ui::NativeLatencySample> = keystroke_present
        .iter()
        .enumerate()
        .map(|(i, &present_ms)| shale_ui::NativeLatencySample {
            index: i,
            cpu_dispatch_ms: 0.14,
            frame_cpu_ms: 0.88,
            input_to_paint_ms: (present_ms - 4.0).max(0.6),
            input_to_present_ms: present_ms,
            display_wait_ms: (present_ms - 5.0).clamp(0.0, 8.333),
            skipped_unrelated_frames: usize::from(i == 0),
            correlated: true,
            detail: "s".to_owned(),
        })
        .collect();
    let discrete_scroll_samples: Vec<shale_ui::NativeLatencySample> = (0..30)
        .map(|i| shale_ui::NativeLatencySample {
            index: i,
            cpu_dispatch_ms: 0.22,
            frame_cpu_ms: 1.35,
            input_to_paint_ms: 3.1,
            input_to_present_ms: 9.4,
            display_wait_ms: 6.0,
            skipped_unrelated_frames: 0,
            correlated: true,
            detail: format!("{}->{}", 9900 - i * 10, 9890 - i * 10),
        })
        .collect();
    let active_stalls: Vec<shale_ui::ActiveScrollStall> = continuous_intervals
        .iter()
        .enumerate()
        .filter(|(_, ms)| **ms > 12.0)
        .map(|(idx, &ms)| shale_ui::ActiveScrollStall {
            frame_index: idx,
            interval_ms: ms,
            frame_cpu_ms: 1.4,
            scroll_top_item_ix: 5000 - idx * 2,
        })
        .collect();
    let stalls_over = active_stalls.len();

    shale_ui::NativeLatencyCapture {
        schema_version: shale_ui::NATIVE_LATENCY_SCHEMA_VERSION,
        captured_at_utc: "2026-01-02T03:04:05Z".to_owned(),
        clock_domain: "std::time::Instant".to_owned(),
        present_boundary_method: shale_ui::PRESENT_BOUNDARY_METHOD.to_owned(),
        platform: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        build_profile: "release".to_owned(),
        message_count: 10_000,
        viewport_width_px: 1440.0,
        viewport_height_px: 900.0,
        display_refresh_interval_ms: Some(8.333),
        display_refresh_hz: Some(120.0),
        system_frame_limits: Vec::new(),
        keystroke_dispatch_mode: "window_dispatch_keystroke".to_owned(),
        scroll_dispatch_mode: "window_scroll_event".to_owned(),
        config: shale_ui::NativeLatencyBenchConfig::default(),
        expected_typed_text: "shales".to_owned(),
        observed_typed_text: "shales".to_owned(),
        characters_in_order: true,
        keystroke_samples,
        discrete_scroll_samples,
        continuous_scroll: shale_ui::ContinuousScrollCapture {
            frames_driven: continuous_intervals.len(),
            frame_intervals_ms: continuous_intervals,
            frame_cpu_ms: vec![1.1; 120],
            stall_threshold_ms: 12.0,
            dropped_frame_threshold_ms: 12.5,
            stalls_over_threshold: stalls_over,
            estimated_dropped_frames: stalls_over,
            scroll_position_changes: 120,
            active_stalls,
        },
    }
}

#[test]
fn native_latency_harness_seeds_isolated_db_passes_env_vars_and_evaluates_capture() {
    let dir = TempDir::new().expect("tempdir");
    let fixture = build_fixture_native_capture(true);
    let fixture_path = dir.path().join("fixture_capture.json");
    fs::write(
        &fixture_path,
        serde_json::to_vec_pretty(&fixture).expect("serialize fixture"),
    )
    .expect("write fixture");

    #[cfg(not(target_os = "windows"))]
    let mock_bin = {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("mock_shale_latency.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nset -e\n[ -n \"$SHALE_BENCH_READY_FILE\" ]\n[ -n \"$SHALE_BENCH_LATENCY_OUT\" ]\n[ -n \"$SHALE_BENCH_LATENCY_CONFIG\" ]\nprintf 'ready\\n' > \"$SHALE_BENCH_READY_FILE\"\ncp '{}' \"$SHALE_BENCH_LATENCY_OUT\"\n",
                fixture_path.display()
            ),
        )
        .expect("write mock script");
        let mut perms = fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).expect("chmod +x");
        script
    };

    #[cfg(target_os = "windows")]
    let mock_bin = {
        let script = dir.path().join("mock_shale_latency.cmd");
        fs::write(
            &script,
            "@echo off\r\nif \"%SHALE_BENCH_READY_FILE%\"==\"\" exit /b 2\r\nif \"%SHALE_BENCH_LATENCY_OUT%\"==\"\" exit /b 3\r\nif \"%SHALE_BENCH_LATENCY_CONFIG%\"==\"\" exit /b 4\r\necho ready> \"%SHALE_BENCH_READY_FILE%\"\r\ncopy /Y \"%~dp0fixture_capture.json\" \"%SHALE_BENCH_LATENCY_OUT%\" >nul\r\nexit /b 0\r\n",
        )
        .expect("write mock cmd");
        script
    };

    let cfg = NativeLatencyHarnessConfig {
        messages: 100,
        per_chat: 100,
        probe: shale_ui::NativeLatencyBenchConfig {
            min_messages: 100,
            ..Default::default()
        },
        // Only a safety limit: the run ends when the mock exits, but a busy machine starts it late.
        timeout_ms: 30_000,
        ..Default::default()
    };

    let report = run_native_latency_with_binary(&mock_bin, &cfg)
        .expect("run native latency harness with mock binary");
    assert!(report.evaluation.passed);
    assert!(report.cold_start_first_frame_ms.is_some());
    assert_eq!(report.capture.message_count, 10_000);
    assert_eq!(report.metrics.keystroke_correlated, 20);
    assert_eq!(report.metrics.discrete_scroll_correlated, 30);

    let json = format_native_latency_json(&report).expect("json report");
    let decoded: NativeLatencyReport = serde_json::from_str(&json).expect("decode json report");
    assert_eq!(decoded.evaluation, report.evaluation);

    let md = format_native_latency_markdown(&report);
    assert!(md.contains("Keystroke -> Frame Presented"));
    assert!(md.contains("Continuous Scroll Frame Interval, 10000 Messages (Active Only)"));
    assert!(md.contains("CPU-Only Timing Breakdown (Strictly Separate from Presentation)"));
}

#[test]
fn native_latency_harness_errors_honestly_when_capture_is_missing() {
    let dir = TempDir::new().expect("tempdir");

    #[cfg(not(target_os = "windows"))]
    let mock_bin = {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join("mock_shale_no_output.sh");
        fs::write(&script, "#!/bin/sh\necho 'capture write failed'\nexit 0\n")
            .expect("write mock script");
        let mut perms = fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).expect("chmod +x");
        script
    };

    #[cfg(target_os = "windows")]
    let mock_bin = {
        let script = dir.path().join("mock_shale_no_output.cmd");
        fs::write(
            &script,
            "@echo off\r\necho capture write failed\r\nexit /b 0\r\n",
        )
        .expect("write mock cmd");
        script
    };

    let cfg = NativeLatencyHarnessConfig {
        messages: 20,
        per_chat: 20,
        probe: shale_ui::NativeLatencyBenchConfig {
            min_messages: 20,
            ..Default::default()
        },
        // Only a safety limit: the run ends when the mock exits, but a busy machine starts it late.
        timeout_ms: 30_000,
        ..Default::default()
    };

    let err = run_native_latency_with_binary(&mock_bin, &cfg)
        .expect_err("missing capture file must return explicit error");
    assert!(
        err.to_string().contains("was not written"),
        "unexpected error: {err}"
    );
    // The app logs to stdout, so the reason must survive from there.
    assert!(
        err.to_string().contains("capture write failed"),
        "unexpected error: {err}"
    );
}

#[test]
fn native_latency_cli_from_capture_writes_reports_and_enforces_budget() {
    let dir = TempDir::new().expect("tempdir");
    let bench_bin = PathBuf::from(env!("CARGO_BIN_EXE_shale-bench"));

    // 1. Passing capture -> exits 0 and writes JSON + Markdown.
    let pass_capture_path = dir.path().join("pass_capture.json");
    fs::write(
        &pass_capture_path,
        serde_json::to_vec_pretty(&build_fixture_native_capture(true)).expect("serialize pass"),
    )
    .expect("write pass capture");
    let pass_json = dir.path().join("reports").join("pass.json");
    let pass_md = dir.path().join("reports").join("pass.md");

    let pass_out = std::process::Command::new(&bench_bin)
        .args(["native-latency", "--from-capture"])
        .arg(&pass_capture_path)
        .arg("--out-json")
        .arg(&pass_json)
        .arg("--out-md")
        .arg(&pass_md)
        .arg("--fail-on-budget")
        .output()
        .expect("run shale-bench native-latency pass");
    assert!(
        pass_out.status.success(),
        "expected pass exit 0, stderr: {}",
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let parsed_pass: NativeLatencyReport =
        serde_json::from_str(&fs::read_to_string(&pass_json).expect("read pass json"))
            .expect("parse pass json");
    assert!(parsed_pass.evaluation.passed);
    let pass_md_text = fs::read_to_string(&pass_md).expect("read pass md");
    assert!(pass_md_text.contains("Overall Hardware Target Verdict | **PASS**"));

    // Offline library helper also loads and evaluates cleanly.
    let loaded = load_and_evaluate_capture_file(&pass_capture_path, DesktopBudgets::default())
        .expect("load_and_evaluate_capture_file");
    assert!(loaded.evaluation.passed);

    // 2. Failing capture -> exits non-zero with --fail-on-budget while still writing reports.
    let fail_capture_path = dir.path().join("fail_capture.json");
    fs::write(
        &fail_capture_path,
        serde_json::to_vec_pretty(&build_fixture_native_capture(false)).expect("serialize fail"),
    )
    .expect("write fail capture");
    let fail_json = dir.path().join("reports").join("fail.json");
    let fail_md = dir.path().join("reports").join("fail.md");

    let fail_out = std::process::Command::new(&bench_bin)
        .args(["native-latency", "--from-capture"])
        .arg(&fail_capture_path)
        .arg("--out-json")
        .arg(&fail_json)
        .arg("--out-md")
        .arg(&fail_md)
        .arg("--fail-on-budget")
        .output()
        .expect("run shale-bench native-latency fail");
    assert!(
        !fail_out.status.success(),
        "expected non-zero exit for budget violation with --fail-on-budget"
    );
    let parsed_fail: NativeLatencyReport =
        serde_json::from_str(&fs::read_to_string(&fail_json).expect("read fail json"))
            .expect("parse fail json");
    assert!(!parsed_fail.evaluation.passed);
    assert_eq!(
        parsed_fail.metrics.continuous_scroll_stalls_over_threshold,
        2
    );
    let fail_md_text = fs::read_to_string(&fail_md).expect("read fail md");
    assert!(fail_md_text.contains("Overall Hardware Target Verdict | **FAIL**"));
    assert!(fail_md_text.contains("Active Continuous-Scroll Stalls"));
}

#[test]
fn native_app_runtime_gates_markdown_and_csv_report_consistency() {
    use shale_bench::{
        ArenaThroughputReport, CiSuiteReport, HardwareInfo, KnowledgeBenchDetail, SummaryStats,
    };

    let dir = TempDir::new().expect("tempdir");

    #[cfg(not(target_os = "windows"))]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_native_shale.py");
        fs::write(
            &script,
            r#"import os, time
rf = os.environ.get("SHALE_BENCH_READY_FILE")
if rf:
    with open(rf, "w", encoding="utf-8") as f:
        f.write("ready\n")
time.sleep(10)
"#,
        )
        .expect("write mock python script");
        (
            PathBuf::from("python3"),
            vec![script.to_string_lossy().into_owned()],
        )
    };

    #[cfg(target_os = "windows")]
    let (binary, extra_args) = {
        let script = dir.path().join("mock_native_shale.cmd");
        fs::write(&script, windows_ready_mock_cmd_script()).expect("write mock cmd script");
        (
            windows_cmd_exe(),
            vec![
                "/D".to_owned(),
                "/C".to_owned(),
                script.to_string_lossy().into_owned(),
            ],
        )
    };

    let opts = AppRuntimeGateOptions {
        runs: 2,
        settle_ms: 150,
        idle_cpu_window_ms: 350,
        startup_timeout_ms: MOCK_APP_STARTUP_TIMEOUT_MS,
        pass_db_flag: false,
        extra_args,
        software_rasterizer: false,
        log_dir: None,
    };

    let budgets = CiBudgets {
        idle_cpu_p50_pct: 50.0,
        idle_cpu_p95_pct: 100.0,
        ..Default::default()
    };
    // Force Gate 9a (cold start) and Gate 9b (idle RSS) to fail their native desktop budgets
    // while Gate 9c (idle CPU) passes, mirroring real native budget-overrun reports.
    let failing_desktop_budgets = DesktopBudgets {
        cold_start_p50_ms: 0.000_1,
        idle_tree_rss_p50_mib: 0.000_1,
        ..DesktopBudgets::default()
    };

    let gates =
        bench_app_runtime_gates_with_binary(&binary, &opts, &budgets, &failing_desktop_budgets)
            .expect("run native mock app runtime gates");
    assert_eq!(gates.len(), 3);
    assert_eq!(gates[0].status, GateStatus::Fail);
    assert_eq!(gates[1].status, GateStatus::Fail);
    assert_eq!(gates[2].status, GateStatus::Pass);

    let cold_p50 = gates[0].stats.expect("gate9a stats").p50;
    let rss_p50 = gates[1].stats.expect("gate9b stats").p50;
    let cpu_p50 = gates[2].stats.expect("gate9c stats").p50;

    let report = CiSuiteReport {
        hardware: HardwareInfo {
            timestamp_utc: "2026-12-19T18:30:00Z".to_owned(),
            os: "Desktop OS".to_owned(),
            kernel: "test".to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            cpu_model: "Native GPU Test Host".to_owned(),
            logical_cores: 8,
            total_ram_mb: 32_768,
            gpu_and_display: "Apple M1 Max (Metal)".to_owned(),
            rustc_version: "rustc 1.100.1".to_owned(),
            build_profile: "release".to_owned(),
        },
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
        budgets,
        desktop_budgets: failing_desktop_budgets,
    };

    let md = format_ci_markdown(&report);
    let csv = format_ci_csv(&report);

    assert!(csv.contains("gate9a_cold_start_first_frame"));
    assert!(csv.contains("gate9b_idle_rss"));
    assert!(csv.contains("gate9c_idle_cpu"));
    assert!(csv.contains(",2,"));
    assert!(csv.contains(",FAIL,"));
    assert!(csv.contains(",PASS,"));

    assert!(md.contains("## 4. Full-GUI Desktop & Cross-Application Targets"));
    assert!(!md.contains("## 4. Unmeasured Full-GUI Desktop & Cross-Application Targets"));

    let sec4 = md.split("## 4.").nth(1).expect("Section 4 present");
    let cold_row = sec4
        .lines()
        .find(|line| line.starts_with("| Cold start to first frame |"))
        .expect("Cold start row");
    assert!(cold_row.contains("**FAIL** (native hardware GPU)"));
    assert!(cold_row.contains(&format!("p50 {cold_p50:.2} ms")));
    assert!(cold_row.contains("n=2"));
    assert!(cold_row.contains("SHALE_BENCH_READY_FILE"));
    assert!(!cold_row.to_ascii_lowercase().contains("not yet measured"));

    let rss_row = sec4
        .lines()
        .find(|line| line.starts_with("| Idle full process-tree RSS / PSS |"))
        .expect("Idle RSS row");
    assert!(rss_row.contains("**FAIL** (native hardware GPU, empty window)"));
    assert!(rss_row.contains(&format!("RSS p50 {rss_p50:.2} MiB")));
    assert!(rss_row.contains("n=2"));

    let cpu_row = sec4
        .lines()
        .find(|line| line.starts_with("| Idle CPU (background) |"))
        .expect("Idle CPU row");
    assert!(cpu_row.contains("**PASS** (native hardware GPU)"));
    assert!(cpu_row.contains(&format!("p50 {cpu_p50:.2}%")));
    assert!(cpu_row.contains("n=2"));

    // Hardware glyph latency, loaded working-set RAM, and competitor baselines stay unmeasured.
    let glyph_row = sec4
        .lines()
        .find(|line| line.starts_with("| Keystroke to glyph |"))
        .expect("Keystroke to glyph row");
    assert!(glyph_row.contains("Not yet measured on hardware GPU"));

    let ws_row = sec4
        .lines()
        .find(|line| line.starts_with("| Full-GUI working-set RAM"))
        .expect("Full-GUI working-set RAM row");
    assert!(ws_row.contains("| Not yet measured | Not yet measured |"));
}

/// Issue #361: switching across a 50 x 500 profile must not retain memory per chat.
///
/// The probe runs in its own process, so neither the seeding below nor tests running in
/// parallel count towards the resident memory it reports.
#[test]
fn chat_switch_50x500_rss_stays_under_budget_and_bounded_across_chats() {
    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("loaded_50x500.db");
    let cfg = SeedConfig::custom(DEFAULT_SEED ^ 0xABCD_0025, 25_000, 500);
    assert_eq!(
        seed_sqlite_database(cfg, &db_path).expect("seed 50x500 db"),
        (50, 25_000)
    );

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_shale-bench"))
        .args(["chat-switch-rss-probe", "--chats", "25", "--cycles", "2"])
        .arg("--db")
        .arg(&db_path)
        .output()
        .expect("run chat-switch RSS probe");
    assert!(
        output.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let probe: ChatSwitchRssProbeResult =
        serde_json::from_slice(&output.stdout).expect("parse probe JSON");
    assert_eq!(probe.chats_available, 50);
    assert_eq!(probe.total_switches, 50);
    assert!(
        probe.branch_switches > 0,
        "the profile must exercise sibling branch switches"
    );
    // RSS reads as 0 where the platform cannot report it, which would pass every bound.
    assert!(probe.rss_before_kb > 0 && probe.rss_after_8_chats_kb > 0);

    let mib = |kb: u64| kb as f64 / 1024.0;
    let budget_mib = CiBudgets::default().working_set_rss_max_mib;
    assert!(
        mib(probe.rss_peak_kb) < budget_mib,
        "peak RSS exceeded {budget_mib:.0} MiB: {probe:?}"
    );
    // Eight chats warm every bounded cache, so the later 42 switches should add almost
    // nothing. Per-chat retention, as in issue #361, added about 80 MiB here.
    let growth_mib = mib(probe.rss_peak_kb) - mib(probe.rss_after_8_chats_kb);
    assert!(
        growth_mib < 30.0,
        "RSS grew by {growth_mib:.1} MiB after the first 8 chats: {probe:?}"
    );
}
