//! Short engine-driven soak that leak-tests the real `ShaleEngine` registries.
//!
//! The RSS verdict is deliberately not asserted here: it needs the longer release run
//! in CI, while registry and task counts are exact even in a debug build on a busy host.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_app::{MAX_CACHED_TREES, MAX_TERMINAL_SNAPSHOTS};
use shale_bench::{
    EngineSoakConfig, MIN_ENGINE_SOAK_WARMUP, format_engine_soak_json, format_engine_soak_markdown,
    run_engine_soak,
};

#[tokio::test]
async fn engine_soak_keeps_registries_and_tasks_bounded() {
    let config = EngineSoakConfig {
        cycles: MIN_ENGINE_SOAK_WARMUP + 24,
        warmup_cycles: MIN_ENGINE_SOAK_WARMUP,
        tokens_per_stream: 16,
        ..EngineSoakConfig::default()
    };
    let report = run_engine_soak(&config)
        .await
        .expect("engine soak should complete");
    let evaluation = &report.evaluation;

    assert!(
        evaluation.registries_bounded
            && evaluation.tasks_bounded
            && evaluation.cancellations_honored,
        "engine leaked: {:?}",
        evaluation.failure_reasons
    );
    assert_eq!(report.cycles_run, config.cycles);

    // Capped registries must have been filled, or staying below the cap proves nothing.
    let last = report.trajectory.last().expect("final sample");
    // Finished replies expire after a while, so a slow run ends with fewer than its maximum.
    let most_snapshots = report
        .trajectory
        .iter()
        .map(|sample| sample.registries.terminal_snapshots)
        .max();
    assert_eq!(most_snapshots, Some(MAX_TERMINAL_SNAPSHOTS));
    assert_eq!(last.registries.cached_trees, MAX_CACHED_TREES);
    // Warmup writes to every pooled conversation once, two per cycle.
    assert_eq!(last.registries.tree_versions, MIN_ENGINE_SOAK_WARMUP * 2);

    let workload = &report.workload;
    assert_eq!(workload.conversation_selections, config.cycles * 2);
    assert_eq!(
        workload.cancelled_turns,
        config.cycles / config.cancel_interval
    );
    assert_eq!(
        workload.completed_turns,
        config.cycles * 2 - workload.cancelled_turns
    );
    let arena_runs = config.cycles / config.arena_interval;
    assert_eq!(workload.cancelled_arenas, arena_runs / 2);
    assert_eq!(workload.completed_arenas, arena_runs - arena_runs / 2);
    assert_eq!(
        workload.branch_compactions,
        config.cycles / config.compact_interval
    );

    let json: serde_json::Value =
        serde_json::from_str(&format_engine_soak_json(&report).expect("serialize report"))
            .expect("valid JSON");
    assert_eq!(
        json["trajectory"][0]["registries"]["active_streams"],
        serde_json::json!(0)
    );
    let markdown = format_engine_soak_markdown(&report);
    assert!(markdown.contains("| Engine terminal snapshots |"));
    assert!(markdown.contains("(warmup)"));
}

#[test]
fn engine_soak_cli_rejects_flags_it_would_ignore() {
    for flag in ["--max-wal-mib", "--knowledge-docs"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_shale-bench"))
            .args(["soak", "--engine", flag, "8"])
            .output()
            .expect("run shale-bench soak --engine");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(flag), "stderr should name {flag}: {stderr}");
    }
}
