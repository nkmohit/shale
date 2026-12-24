//! The measurements that need no window: tree, search, memory and streaming.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use shale_core::ConversationTree;
use tempfile::TempDir;

use crate::budgets::{GateMeasurement, GateStatus, LatencyBucket, worst_bucket};
use crate::corpus::fts5_query_buckets;
use crate::mock_server::{
    ArenaThroughputReport, MOCK_ARENA_MODELS, MockServerConfig, consume_arena_streams,
    spawn_mock_server,
};
use crate::seed::{
    SeedConfig, generate_single_branching_tree, open_shale_store, seed_sqlite_database,
};
use crate::stats::{SummaryStats, fastest_per_sample};

use super::binary::resolve_bench_binary;
use super::{CiRunConfig, WorkingSetProbeResult, run_working_set_probe};

pub(crate) fn bench_conversation_tree(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, GateMeasurement)> {
    let fixture = generate_single_branching_tree(
        config.seed,
        config.tree_messages,
        config.tree_switch_depth,
    )?;

    let warmup_runs = 2usize;
    let measured_runs = if cfg!(debug_assertions) {
        7usize
    } else {
        15usize
    };

    for _ in 0..warmup_runs {
        let conv = fixture.conversation.clone();
        let msgs = fixture.messages.clone();
        let tree = ConversationTree::from_messages(conv, msgs)
            .context("warmup ConversationTree::from_messages failed")?;
        std::hint::black_box(tree.len());
    }

    let mut load_samples_ms = Vec::with_capacity(measured_runs);
    let mut retained_tree: Option<ConversationTree> = None;

    for _ in 0..measured_runs {
        let conv = fixture.conversation.clone();
        let msgs = fixture.messages.clone();
        let t0 = Instant::now();
        let tree = ConversationTree::from_messages(conv, msgs)
            .context("measured ConversationTree::from_messages failed")?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        std::hint::black_box(tree.len());
        load_samples_ms.push(elapsed_ms);
        retained_tree = Some(tree);
    }

    let load_stats = SummaryStats::from_samples(&load_samples_ms);
    let load_status =
        GateMeasurement::evaluate_upper_bound(load_stats.p50, config.budgets.tree_load_10k_p50_ms);
    let target_note = if load_stats.p50 <= config.budgets.tree_load_10k_target_ms {
        format!(
            "meets < {:.0} ms O(N) target ({} nodes, max trunk depth >= {})",
            config.budgets.tree_load_10k_target_ms,
            fixture.messages.len(),
            fixture.pivot_depth
        )
    } else {
        format!(
            "{} nodes (profile={}, target < {:.0} ms in release with O(N) cycle check)",
            fixture.messages.len(),
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            config.budgets.tree_load_10k_target_ms
        )
    };

    let gate_load = GateMeasurement {
        gate_id: "gate1a_tree_load".to_owned(),
        title: "ConversationTree Load".to_owned(),
        workload: format!(
            "{} branching messages (`from_messages`)",
            fixture.messages.len()
        ),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {:.1} ms", config.budgets.tree_load_10k_p50_ms),
        budget_limit: config.budgets.tree_load_10k_p50_ms,
        stats: Some(load_stats),
        status: load_status,
        notes: target_note,
    };

    // Gate 1b: Measure `switch_sibling` alternating +1 / -1 at `fixture.pivot_depth`.
    let mut tree = match retained_tree {
        Some(t) => t,
        None => ConversationTree::from_messages(fixture.conversation, fixture.messages)?,
    };

    let verified_depth = tree
        .active_path(fixture.pivot_primary_id)
        .len()
        .saturating_sub(1);

    for i in 0..10usize {
        if i % 2 == 0 {
            let _ = tree.switch_sibling(fixture.pivot_primary_id, 1)?;
        } else {
            let _ = tree.switch_sibling(fixture.pivot_alt_sibling_id, -1)?;
        }
    }

    let switch_iters = 100usize;
    let mut switch_samples_ms = Vec::with_capacity(switch_iters);
    for i in 0..switch_iters {
        let t0 = Instant::now();
        let leaf = if i % 2 == 0 {
            tree.switch_sibling(fixture.pivot_primary_id, 1)?
        } else {
            tree.switch_sibling(fixture.pivot_alt_sibling_id, -1)?
        };
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        std::hint::black_box(leaf);
        switch_samples_ms.push(elapsed_ms);
    }

    let switch_stats = SummaryStats::from_samples(&switch_samples_ms);
    let switch_status = GateMeasurement::evaluate_upper_bound(
        switch_stats.p50,
        config.budgets.tree_switch_d1000_p50_ms,
    );

    let gate_switch = GateMeasurement {
        gate_id: "gate1b_tree_switch".to_owned(),
        title: "ConversationTree Branch Switch".to_owned(),
        workload: format!("`switch_sibling` at depth {verified_depth} ({switch_iters} switches)"),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {:.1} ms", config.budgets.tree_switch_d1000_p50_ms),
        budget_limit: config.budgets.tree_switch_d1000_p50_ms,
        stats: Some(switch_stats),
        status: switch_status,
        notes: format!(
            "O(depth) ancestor update + preferred leaf descent ({:.1} µs median)",
            switch_stats.p50 * 1_000.0
        ),
    };

    Ok((gate_load, gate_switch))
}

/// Corpora below this size have too few messages for the expected hits of each query bucket.
pub(super) const MIN_MESSAGES_FOR_EXPECTED_HITS: usize = 10_000;

pub(crate) fn bench_sqlite_fts5(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, Vec<LatencyBucket>)> {
    const GATE_ID: &str = "gate2_sqlite_fts5";
    const SEARCH_LIMIT: usize = 50;
    let temp_dir = TempDir::new().context("failed to create temp directory for FTS5 benchmark")?;
    let db_path = temp_dir.path().join("shale_fts5_bench.sqlite");

    let seed_cfg = SeedConfig::custom(
        config.seed,
        config.fts_messages,
        config.fts_messages_per_chat,
    );

    let seed_start = Instant::now();
    let (conv_count, msg_count) = seed_sqlite_database(seed_cfg, &db_path)?;
    let seed_secs = seed_start.elapsed().as_secs_f64();

    let query_buckets = fts5_query_buckets(conv_count, SEARCH_LIMIT);
    let query_count: usize = query_buckets.iter().map(|b| b.queries.len()).sum();
    let mut total_hits = 0usize;
    let mut unexpected_hits = Vec::new();
    let mut passes = Vec::with_capacity(config.latency_passes.max(1));
    for pass in 0..config.latency_passes.max(1) {
        // A new store has an empty page cache, so every pass does the same work.
        let store = open_shale_store(&db_path)?;
        // Not one of the measured queries, whose pages would then be cached already.
        store
            .search_messages("warmup", SEARCH_LIMIT)
            .context("warmup Store::search_messages failed")?;

        let mut samples_ms = Vec::with_capacity(query_count);
        for bucket in &query_buckets {
            for query in &bucket.queries {
                let started_at = Instant::now();
                let (hits, _) = store
                    .search_messages(query, SEARCH_LIMIT)
                    .with_context(|| format!("Store::search_messages failed for '{query}'"))?;
                samples_ms.push(started_at.elapsed().as_secs_f64() * 1_000.0);
                if pass == 0 {
                    total_hits += hits.len();
                    let (fewest, most) = bucket.expected_hits;
                    if msg_count >= MIN_MESSAGES_FOR_EXPECTED_HITS
                        && !(fewest..=most).contains(&hits.len())
                    {
                        unexpected_hits.push(format!(
                            "'{query}' ({}) returned {} hits, expected {fewest} to {most}",
                            bucket.name,
                            hits.len()
                        ));
                    }
                }
                std::hint::black_box(hits);
            }
        }
        passes.push(samples_ms);
    }
    let samples_ms =
        fastest_per_sample(&passes).context("FTS5 passes recorded different sample counts")?;

    let mut remaining = samples_ms.as_slice();
    let mut buckets = Vec::with_capacity(query_buckets.len());
    for bucket in &query_buckets {
        let (bucket_samples, rest) = remaining.split_at(bucket.queries.len());
        remaining = rest;
        buckets.push(LatencyBucket::new(
            GATE_ID,
            bucket.name,
            bucket_samples,
            config.budgets.fts5_100k_p50_ms,
            Some(config.budgets.fts5_100k_p95_ms),
        ));
    }
    let worst = worst_bucket(&buckets).context("Gate 2 needs a query bucket")?;

    let db_bytes = fs::metadata(&db_path).map_or(0, |m| m.len())
        + fs::metadata(temp_dir.path().join("shale_fts5_bench.sqlite-wal")).map_or(0, |m| m.len());
    let db_mib = (db_bytes as f64) / (1_024.0 * 1_024.0);

    let failed = !unexpected_hits.is_empty() || buckets.iter().any(LatencyBucket::fails_gate);
    let mut notes = format!(
        "slowest bucket: {}; {total_hits} ranked hits across {query_count} `shale-store` queries (fastest of {} passes per query); DB size {db_mib:.1} MiB (seeded in {seed_secs:.2}s, WAL + porter unicode61)",
        worst.name,
        config.latency_passes.max(1)
    );
    if !unexpected_hits.is_empty() {
        let _ = write!(notes, "; WRONG WORKLOAD: {}", unexpected_hits.join("; "));
    }

    let gate = GateMeasurement {
        gate_id: GATE_ID.to_owned(),
        title: "SQLite FTS5 Search".to_owned(),
        workload: format!(
            "{msg_count} messages ({conv_count} chats × {}), {query_count} `Store::search_messages` queries in {} buckets (`LIMIT {SEARCH_LIMIT}`)",
            config.fts_messages_per_chat,
            buckets.len()
        ),
        unit: "ms".to_owned(),
        budget_label: format!(
            "p50 < {:.1} ms & p95 < {:.1} ms",
            config.budgets.fts5_100k_p50_ms, config.budgets.fts5_100k_p95_ms
        ),
        budget_limit: config.budgets.fts5_100k_p95_ms,
        stats: Some(worst.stats),
        status: if failed {
            GateStatus::Fail
        } else {
            GateStatus::Pass
        },
        notes,
    };
    Ok((gate, buckets))
}

pub(super) fn bench_working_set_rss(config: &CiRunConfig) -> Result<GateMeasurement> {
    let total_ws_messages = config.working_set_chats * config.working_set_messages_per_chat;

    let temp_dir =
        TempDir::new().context("failed to create temp directory for working-set SQLite DB")?;
    let db_path = temp_dir.path().join("shale_working_set.sqlite");
    let ws_cfg = SeedConfig::custom(
        config.seed ^ 0xABCD_0025,
        total_ws_messages,
        config.working_set_messages_per_chat,
    );

    // Seed the database and close all parent handles before probing in an isolated child process.
    let _ = seed_sqlite_database(ws_cfg, &db_path)?;

    let (probe, isolation_label) = match resolve_bench_binary(config.bench_binary_path.as_deref()) {
        Some(probe_bin) => (
            spawn_isolated_working_set_probe(&probe_bin, &db_path)?,
            "isolated child process",
        ),
        None => (
            run_working_set_probe(&db_path)?,
            "in-process fallback (probe binary unavailable)",
        ),
    };

    let rss_after_mib = (probe.rss_after_kb as f64) / 1_024.0;
    let delta_mib = (probe.rss_after_kb.saturating_sub(probe.rss_before_kb) as f64) / 1_024.0;
    let pss_note = probe.pss_after_kb.map_or_else(
        || "PSS n/a on platform".to_owned(),
        |pss_kb| format!("PSS {:.1} MiB", (pss_kb as f64) / 1_024.0),
    );

    let status = if probe.rss_after_kb > 0
        && probe.loaded_messages == total_ws_messages
        && probe.loaded_chats == config.working_set_chats
    {
        GateMeasurement::evaluate_upper_bound(rss_after_mib, config.budgets.working_set_rss_max_mib)
    } else {
        GateStatus::Fail
    };

    Ok(GateMeasurement {
        gate_id: "gate3_working_set_rss".to_owned(),
        title: "Store Working-Set RSS (Headless)".to_owned(),
        workload: format!(
            "{} chats × {} messages = {} loaded `shale-store` trees + summaries + WAL handle (headless `Store::load_tree` probe; excludes GPUI, fonts, layout, GPU buffers)",
            probe.loaded_chats, config.working_set_messages_per_chat, probe.loaded_messages
        ),
        unit: "MiB".to_owned(),
        budget_label: format!("< {:.0} MiB", config.budgets.working_set_rss_max_mib),
        budget_limit: config.budgets.working_set_rss_max_mib,
        stats: Some(SummaryStats::single(rss_after_mib)),
        status,
        notes: format!(
            "VmRSS {rss_after_mib:.1} MiB ({pss_note}; working-set delta +{delta_mib:.1} MiB; {isolation_label}; library-only, not full GUI app RAM)"
        ),
    })
}

fn spawn_isolated_working_set_probe(
    probe_bin: &Path,
    db_path: &Path,
) -> Result<WorkingSetProbeResult> {
    let output = Command::new(probe_bin)
        .arg("working-set-probe")
        .arg("--db")
        .arg(db_path)
        .stdin(Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "failed spawning isolated working-set probe '{}'",
                probe_bin.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "isolated working-set probe exited with {}: {}",
            output.status,
            stderr.trim()
        );
    }

    let stdout = String::from_utf8(output.stdout)
        .context("isolated working-set probe emitted non-UTF-8 stdout")?;
    serde_json::from_str::<WorkingSetProbeResult>(stdout.trim()).with_context(|| {
        format!(
            "failed to parse working-set probe JSON output: {}",
            stdout.trim()
        )
    })
}

pub(super) async fn bench_arena_parallel_sse(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, ArenaThroughputReport)> {
    let mock_cfg = MockServerConfig {
        bind_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        tokens_per_sec: config.arena_tps,
        ttft_ms: config.arena_ttft_ms,
        tokens_per_response: config.arena_tokens_per_column,
        seed: config.seed,
        ..MockServerConfig::default()
    };

    let server = spawn_mock_server(mock_cfg).await?;
    let base_url = server.base_url_v1();
    let models: Vec<&str> = MOCK_ARENA_MODELS.iter().map(|&(id, ..)| id).collect();

    let report = consume_arena_streams(
        &base_url,
        &models,
        config.arena_tokens_per_column,
        Duration::from_millis(8),
        config.seed,
    )
    .await?;

    server.shutdown().await;

    let all_usage_accurate = report.columns.iter().all(|c| {
        c.usage
            .is_some_and(|u| u.output_tokens == config.arena_tokens_per_column as u64)
    });
    // Each 8 ms coalescing window can emit at most `total_ms / 8 + 15` flushes per column.
    let coalescing_bounded = report.columns.iter().all(|c| {
        let max_expected = ((c.latency.total_ms / 8) as usize).saturating_add(15);
        c.coalesced_flushes > 0 && c.coalesced_flushes <= max_expected
    });
    // Genuine 8 ms coalescing must merge multi-token bursts so flushes < raw token chunks.
    let coalescing_effective = report
        .columns
        .iter()
        .all(|c| c.token_chunks_received <= 1 || c.coalesced_flushes < c.token_chunks_received);
    let markdown_exercised = report.columns.iter().all(|c| c.markdown_blocks_parsed > 0);

    let flush_p95 = report.flush_cpu_stats_ms.p95;
    let status = if report.dropped_tokens == 0
        && report.exact_content_match
        && all_usage_accurate
        && coalescing_bounded
        && coalescing_effective
        && markdown_exercised
        && flush_p95 <= config.budgets.arena_flush_cpu_p95_ms
    {
        GateStatus::Pass
    } else {
        GateStatus::Fail
    };

    let avg_ttft = report
        .columns
        .iter()
        .map(|c| c.latency.ttft_ms as f64)
        .sum::<f64>()
        / (report.columns.len() as f64);
    let reduction_pct = if report.total_tokens_received > 0 {
        (1.0 - (report.total_flushes as f64) / (report.total_tokens_received as f64)) * 100.0
    } else {
        0.0
    };

    let gate = GateMeasurement {
        gate_id: "gate4_arena_4way_sse".to_owned(),
        title: "4-Way Arena Flush CPU, Tokens Dropped (Headless)".to_owned(),
        workload: format!(
            "4 concurrent `shale-providers` streams × {:.0} tok/s ({} tokens, 8 ms coalescer + Markdown string append/block split; no GPUI layout/paint)",
            config.arena_tps, report.expected_total_tokens
        ),
        unit: "ms".to_owned(),
        budget_label: format!(
            "p95 < {:.1} ms/flush & 0 dropped tokens",
            config.budgets.arena_flush_cpu_p95_ms
        ),
        budget_limit: config.budgets.arena_flush_cpu_p95_ms,
        stats: Some(report.flush_cpu_stats_ms),
        status,
        notes: format!(
            "{}/{} tokens verified ({} dropped tokens; does not measure token-to-pixel or dropped frames), {:.1} agg tok/s, avg TTFT {:.1} ms, {} coalesced flushes ({reduction_pct:.0}% reduction), {} Markdown blocks parsed",
            report.total_tokens_received,
            report.expected_total_tokens,
            report.dropped_tokens,
            report.aggregate_tokens_per_sec,
            avg_ttft,
            report.total_flushes,
            report.total_markdown_blocks_parsed,
        ),
    };

    Ok((gate, report))
}
