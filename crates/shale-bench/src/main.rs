//! Command-line entry point for `shale-bench`.
//!
//! Subcommands:
//! - `shale-bench ci`          — run deterministic CI performance gates & emit Markdown/CSV
//! - `shale-bench soak`        — run long-running memory & SQLite WAL stability soak benchmark
//! - `shale-bench seed`        — export deterministic 1k/10k/100k SQLite, JSON, & ChatGPT datasets
//! - `shale-bench mock-server` — run standalone OpenAI-compatible SSE server (`80 tok/s` default)
//! - `shale-bench latency-samples` — write the median latencies of one short run as JSON
//! - `shale-bench regression`  — compare those latencies with another build of `shale-bench`
//! - `shale-bench compare`     — run N cold-launch process-tree RSS/PSS cross-app comparisons

use std::collections::HashMap;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use shale_bench::{
    AppTargetSpec, CacheDropPolicy, CiRunConfig, CompareConfig, CompareDataset, CompareRunMode,
    DEFAULT_MAX_SLOWDOWN_PCT, DEFAULT_REGRESSION_ROUNDS, DEFAULT_SEED, MockFaultInjection,
    MockServerConfig, RegressionConfig, SeedConfig, SeedPreset, SoakConfig,
    compare::apply_target_overrides, export_chatgpt_json, export_portable_json, format_ci_csv,
    format_ci_markdown, format_compare_csv, format_compare_markdown, format_regression_report,
    format_soak_json, format_soak_markdown, measure_latency_samples, run_ci_suite, run_comparison,
    run_regression_check, run_soak_benchmark, run_standalone_mock_server, run_working_set_probe,
    seed_sqlite_database,
};

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_top_help();
        return Ok(());
    };

    match cmd {
        "-h" | "--help" | "help" => {
            print_top_help();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("shale-bench {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "ci" => cmd_ci(&args[1..]).await,
        "soak" => cmd_soak(&args[1..]).await,
        "seed" => cmd_seed(&args[1..]),
        "mock-server" => cmd_mock_server(&args[1..]).await,
        "compare" => cmd_compare(&args[1..]),
        "latency-samples" => cmd_latency_samples(&args[1..]),
        "regression" => cmd_regression(&args[1..]),
        "working-set-probe" => cmd_working_set_probe(&args[1..]),
        other => bail!("unknown subcommand '{other}'. Run `shale-bench --help` for usage."),
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn cmd_ci(args: &[String]) -> Result<()> {
    let mut cfg = CiRunConfig::default();
    let mut explicit_tree_msgs: Option<usize> = None;
    let mut explicit_fts_msgs: Option<usize> = None;
    let mut explicit_knowledge_docs: Option<usize> = None;
    let mut out_md: Option<PathBuf> = None;
    let mut out_csv: Option<PathBuf> = None;
    let mut fail_on_budget = false;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_ci_help();
                return Ok(());
            }
            "--messages" => {
                let n = parse_next_usize(args, &mut i, "--messages")?;
                cfg = cfg.with_message_scale(n);
            }
            "--tree-messages" => {
                explicit_tree_msgs = Some(parse_next_usize(args, &mut i, "--tree-messages")?);
            }
            "--fts-messages" => {
                explicit_fts_msgs = Some(parse_next_usize(args, &mut i, "--fts-messages")?);
            }
            "--rss-chats" => {
                cfg.working_set_chats = parse_next_usize(args, &mut i, "--rss-chats")?.max(1);
            }
            "--rss-per-chat" => {
                cfg.working_set_messages_per_chat =
                    parse_next_usize(args, &mut i, "--rss-per-chat")?.max(2);
            }
            "--arena-tps" => {
                cfg.arena_tps = parse_next_f64(args, &mut i, "--arena-tps")?;
            }
            "--arena-ttft-ms" => {
                cfg.arena_ttft_ms = parse_next_u64(args, &mut i, "--arena-ttft-ms")?;
            }
            "--arena-tokens" => {
                cfg.arena_tokens_per_column =
                    parse_next_usize(args, &mut i, "--arena-tokens")?.max(1);
            }
            "--binary" => {
                cfg.binary_path = Some(PathBuf::from(next_arg(args, &mut i, "--binary")?));
            }
            "--bench-binary" => {
                cfg.bench_binary_path =
                    Some(PathBuf::from(next_arg(args, &mut i, "--bench-binary")?));
            }
            "--require-binary" => {
                cfg.require_binary = true;
            }
            "--knowledge-docs" => {
                explicit_knowledge_docs = Some(parse_next_usize(args, &mut i, "--knowledge-docs")?);
            }
            "--knowledge-top-k" => {
                cfg.knowledge_top_k = parse_next_usize(args, &mut i, "--knowledge-top-k")?.max(1);
            }
            "--ui-scroll-steps" => {
                cfg.ui_scroll_steps = parse_next_usize(args, &mut i, "--ui-scroll-steps")?.max(5);
            }
            "--ui-scroll-rows" => {
                cfg.ui_scroll_rows = parse_next_usize(args, &mut i, "--ui-scroll-rows")?;
            }
            "--latency-passes" => {
                cfg.latency_passes = parse_next_usize(args, &mut i, "--latency-passes")?.max(1);
            }
            "--ui-token-samples" => {
                cfg.ui_token_samples = parse_next_usize(args, &mut i, "--ui-token-samples")?.max(5);
            }
            "--ui-keystroke-samples" => {
                cfg.ui_keystroke_samples =
                    parse_next_usize(args, &mut i, "--ui-keystroke-samples")?.max(5);
            }
            "--skip-ui-gates" => {
                cfg.skip_ui_gates = true;
            }
            "--app-gates" => {
                cfg.enable_app_gates = true;
            }
            "--require-app-gates" => {
                cfg.enable_app_gates = true;
                cfg.require_app_gates = true;
            }
            "--app-runs" => {
                cfg.app_runs = parse_next_usize(args, &mut i, "--app-runs")?.max(1);
            }
            "--app-settle-ms" => {
                cfg.app_settle_ms = parse_next_u64(args, &mut i, "--app-settle-ms")?;
            }
            "--app-idle-cpu-ms" => {
                cfg.app_idle_cpu_ms = parse_next_u64(args, &mut i, "--app-idle-cpu-ms")?.max(250);
            }
            "--app-startup-timeout-ms" => {
                cfg.app_startup_timeout_ms =
                    parse_next_u64(args, &mut i, "--app-startup-timeout-ms")?.max(1_000);
            }
            "--app-log-dir" => {
                cfg.app_log_dir = Some(PathBuf::from(next_arg(args, &mut i, "--app-log-dir")?));
            }
            "--seed" => {
                cfg.seed = parse_u64_radix(next_arg(args, &mut i, "--seed")?)?;
            }
            "--out-md" => {
                out_md = Some(PathBuf::from(next_arg(args, &mut i, "--out-md")?));
            }
            "--out-csv" => {
                out_csv = Some(PathBuf::from(next_arg(args, &mut i, "--out-csv")?));
            }
            "--fail-on-budget" => {
                fail_on_budget = true;
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench ci`"),
        }
        i += 1;
    }

    if let Some(tree_n) = explicit_tree_msgs {
        cfg.tree_messages = tree_n.max(4);
    }
    if let Some(fts_n) = explicit_fts_msgs {
        cfg.fts_messages = fts_n.max(10);
    }
    if let Some(knowledge_n) = explicit_knowledge_docs {
        cfg.knowledge_docs = knowledge_n.max(1);
    }

    println!(
        "Running Shale deterministic CI benchmark suite (profile={}, seed=0x{:016X})...",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        cfg.seed
    );

    if cfg!(debug_assertions) && fail_on_budget && !cfg.skip_ui_gates {
        println!(
            "The ceilings are for optimized builds, so the UI gates will probably fail in this one. Use `--release` or `--skip-ui-gates`."
        );
    }

    let report = run_ci_suite(&cfg).await?;
    let markdown = format_ci_markdown(&report);
    let csv = format_ci_csv(&report);

    println!();
    for g in &report.gates {
        let summary_str = match g.stats {
            Some(s) if s.count == 1 => format!("{:.2} {}", s.p50, g.unit),
            Some(s) => format!(
                "p50={:.3} {} | p95={:.3} {} | p99={:.3} {}",
                s.p50, g.unit, s.p95, g.unit, s.p99, g.unit
            ),
            None => "unmeasured".to_owned(),
        };
        println!(
            "  [{:<7}] {:<34} {:<46} (budget: {})",
            g.status, g.title, summary_str, g.budget_label
        );
        println!("            {}", g.notes.replace('\n', "\n            "));
        for bucket in report
            .latency_buckets
            .iter()
            .filter(|bucket| bucket.gate_id == g.gate_id)
        {
            println!(
                "            - [{}] {:<32} n={:<5} p50={:.3} ms | p95={:.3} ms | max={:.3} ms",
                bucket.status_label(),
                bucket.name,
                bucket.stats.count,
                bucket.stats.p50,
                bucket.stats.p95,
                bucket.stats.max
            );
        }
    }
    println!();

    if let Some(md_path) = out_md {
        write_file_creating_parent(&md_path, markdown.as_bytes())?;
        println!("Wrote Markdown benchmark report to {}", md_path.display());
    }
    if let Some(csv_path) = out_csv {
        write_file_creating_parent(&csv_path, csv.as_bytes())?;
        println!("Wrote CSV benchmark metrics to {}", csv_path.display());
    }

    if fail_on_budget && report.has_failures() {
        bail!("one or more CI performance gates exceeded budget (--fail-on-budget)");
    }

    Ok(())
}

/// Corpus size of `latency-samples` and `regression`, the same as in the fast CI gates.
const REGRESSION_MESSAGES: usize = 10_000;

fn cmd_latency_samples(args: &[String]) -> Result<()> {
    let mut messages = REGRESSION_MESSAGES;
    let mut out_json: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_regression_help();
                return Ok(());
            }
            "--messages" => messages = parse_next_usize(args, &mut i, "--messages")?,
            "--out-json" => {
                out_json = Some(PathBuf::from(next_arg(args, &mut i, "--out-json")?));
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench latency-samples`"),
        }
        i += 1;
    }
    let samples = measure_latency_samples(messages)?;
    let json = serde_json::to_string_pretty(&samples).context("failed to encode samples")?;
    match out_json {
        Some(path) => write_file_creating_parent(&path, json.as_bytes()),
        None => {
            println!("{json}");
            Ok(())
        }
    }
}

fn cmd_regression(args: &[String]) -> Result<()> {
    let mut baseline: Option<PathBuf> = None;
    let mut cfg = RegressionConfig {
        baseline: PathBuf::new(),
        candidate: std::env::current_exe().context("cannot find this shale-bench binary")?,
        rounds: DEFAULT_REGRESSION_ROUNDS,
        messages: REGRESSION_MESSAGES,
        max_slowdown_pct: DEFAULT_MAX_SLOWDOWN_PCT,
    };
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_regression_help();
                return Ok(());
            }
            "--baseline" => {
                baseline = Some(PathBuf::from(next_arg(args, &mut i, "--baseline")?));
            }
            "--candidate" => {
                cfg.candidate = PathBuf::from(next_arg(args, &mut i, "--candidate")?);
            }
            "--rounds" => cfg.rounds = parse_next_usize(args, &mut i, "--rounds")?.max(1),
            "--messages" => cfg.messages = parse_next_usize(args, &mut i, "--messages")?,
            "--max-slowdown-pct" => {
                cfg.max_slowdown_pct = parse_next_f64(args, &mut i, "--max-slowdown-pct")?;
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench regression`"),
        }
        i += 1;
    }
    cfg.baseline = baseline.context("`shale-bench regression` needs `--baseline <PATH>`")?;

    println!(
        "Comparing {} with {} in {} alternating rounds...",
        cfg.candidate.display(),
        cfg.baseline.display(),
        cfg.rounds
    );
    let report = run_regression_check(&cfg)?;
    print!("{}", format_regression_report(&report));
    if report.has_regressions() {
        bail!(
            "at least one median latency is more than {:.0}% slower than on the baseline",
            cfg.max_slowdown_pct
        );
    }
    Ok(())
}

async fn cmd_soak(args: &[String]) -> Result<()> {
    let mut cfg = SoakConfig::default();
    let mut explicit_warmup: Option<usize> = None;
    let mut explicit_sample_every: Option<usize> = None;
    let mut out_json: Option<PathBuf> = None;
    let mut out_md: Option<PathBuf> = None;
    let mut fail_on_budget = true;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_soak_help();
                return Ok(());
            }
            "--cycles" => {
                cfg.cycles = parse_next_usize(args, &mut i, "--cycles")?;
            }
            "--warmup" => {
                explicit_warmup = Some(parse_next_usize(args, &mut i, "--warmup")?);
            }
            "--max-rss-growth-mib" => {
                cfg.max_rss_growth_mib = parse_next_f64(args, &mut i, "--max-rss-growth-mib")?;
            }
            "--max-rss-growth-pct" => {
                cfg.max_rss_growth_pct = parse_next_f64(args, &mut i, "--max-rss-growth-pct")?;
            }
            "--max-wal-mib" => {
                cfg.max_wal_mib = parse_next_f64(args, &mut i, "--max-wal-mib")?;
            }
            "--sample-every" => {
                explicit_sample_every =
                    Some(parse_next_usize(args, &mut i, "--sample-every")?.max(1));
            }
            "--tokens" => {
                cfg.tokens_per_stream = parse_next_usize(args, &mut i, "--tokens")?.max(8);
            }
            "--tps" => {
                cfg.mock_tps = parse_next_f64(args, &mut i, "--tps")?.max(100.0);
            }
            "--ttft-ms" => {
                cfg.mock_ttft_ms = parse_next_u64(args, &mut i, "--ttft-ms")?;
            }
            "--knowledge-docs" => {
                cfg.knowledge_docs = parse_next_usize(args, &mut i, "--knowledge-docs")?.max(4);
            }
            "--seed" => {
                cfg.seed = parse_u64_radix(next_arg(args, &mut i, "--seed")?)?;
            }
            "--out" | "--out-json" => {
                out_json = Some(PathBuf::from(next_arg(args, &mut i, "--out")?));
            }
            "--out-md" => {
                out_md = Some(PathBuf::from(next_arg(args, &mut i, "--out-md")?));
            }
            "--fail-on-budget" => {
                fail_on_budget = true;
            }
            "--no-fail" => {
                fail_on_budget = false;
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench soak`"),
        }
        i += 1;
    }

    cfg.warmup_cycles = match explicit_warmup {
        Some(w) => w,
        None if cfg.cycles <= cfg.warmup_cycles => (cfg.cycles / 5).max(1),
        None => cfg.warmup_cycles,
    };
    if let Some(every) = explicit_sample_every {
        cfg.sample_interval = every;
    } else if cfg.cycles < 100 {
        cfg.sample_interval = (cfg.cycles / 10).max(1);
    }

    cfg.validate()?;

    println!(
        "Running Shale soak memory & WAL stability benchmark (cycles={}, warmup={}, max_rss_growth={:.1} MiB, max_wal={:.1} MiB, profile={}, seed=0x{:016X})...",
        cfg.cycles,
        cfg.warmup_cycles,
        cfg.max_rss_growth_mib,
        cfg.max_wal_mib,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        cfg.seed
    );

    let report = run_soak_benchmark(&cfg).await?;
    let json = format_soak_json(&report)?;
    let markdown = format_soak_markdown(&report);

    println!();
    println!(
        "  [{:<4}] Post-warmup RSS growth: {:+.2} MiB ({:+.1}%) | warmup={:.2} MiB -> final={:.2} MiB | peak={:.2} MiB | slope={:+.3} MiB/100 cycles (budget <= {:.1} MiB)",
        if report.evaluation.rss_within_budget {
            "PASS"
        } else {
            "FAIL"
        },
        report.rss_growth_mib,
        report.rss_growth_pct,
        report.warmup_rss_mib,
        report.final_rss_mib,
        report.peak_post_warmup_rss_mib,
        report.rss_slope_mib_per_100_cycles,
        cfg.max_rss_growth_mib,
    );
    println!(
        "  [{:<4}] SQLite WAL bounded:     peak={:.3} MiB | final={:.3} MiB | db={:.2} MiB | checkpoints={} (budget <= {:.1} MiB)",
        if report.evaluation.wal_within_budget {
            "PASS"
        } else {
            "FAIL"
        },
        report.peak_wal_mib,
        report.final_wal_mib,
        report.final_db_mib,
        report.workload.wal_checkpoints,
        cfg.max_wal_mib,
    );
    println!(
        "  [{:<4}] Streams & caches:       completed={} | cancelled={} | missed_cancels={} | arena={} (cancelled={}) | rag={} | dropped_tokens={} | ui_citations={}",
        if report.evaluation.zero_dropped_tokens
            && report.evaluation.cancellations_honored
            && report.evaluation.caches_bounded
        {
            "PASS"
        } else {
            "FAIL"
        },
        report.workload.completed_streams,
        report.workload.cancelled_streams,
        report.workload.missed_cancellations,
        report.workload.arena_runs,
        report.workload.arena_cancellations,
        report.workload.rag_queries,
        report.workload.dropped_tokens,
        report.final_ui_citations_cached,
    );
    println!();

    if let Some(json_path) = out_json {
        write_file_creating_parent(&json_path, json.as_bytes())?;
        println!(
            "Wrote JSON soak trajectory report to {}",
            json_path.display()
        );
    }
    if let Some(md_path) = out_md {
        write_file_creating_parent(&md_path, markdown.as_bytes())?;
        println!(
            "Wrote Markdown soak trajectory report to {}",
            md_path.display()
        );
    }

    if fail_on_budget && !report.evaluation.passed {
        bail!(
            "soak stability benchmark failed: {}",
            report.evaluation.failure_reasons.join("; ")
        );
    }

    Ok(())
}

fn cmd_seed(args: &[String]) -> Result<()> {
    let mut preset_arg: Option<String> = None;
    let mut custom_messages: Option<usize> = None;
    let mut per_chat: usize = 50;
    let mut seed: u64 = DEFAULT_SEED;
    let mut out_dir: Option<PathBuf> = None;
    let mut sqlite_path: Option<PathBuf> = None;
    let mut json_path: Option<PathBuf> = None;
    let mut chatgpt_path: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_seed_help();
                return Ok(());
            }
            "--preset" => {
                preset_arg = Some(next_arg(args, &mut i, "--preset")?.to_owned());
            }
            "--messages" => {
                custom_messages = Some(parse_next_usize(args, &mut i, "--messages")?);
            }
            "--per-chat" => {
                per_chat = parse_next_usize(args, &mut i, "--per-chat")?.max(2);
            }
            "--seed" => {
                seed = parse_u64_radix(next_arg(args, &mut i, "--seed")?)?;
            }
            "--out-dir" => {
                out_dir = Some(PathBuf::from(next_arg(args, &mut i, "--out-dir")?));
            }
            "--sqlite" => {
                sqlite_path = Some(PathBuf::from(next_arg(args, &mut i, "--sqlite")?));
            }
            "--json" => {
                json_path = Some(PathBuf::from(next_arg(args, &mut i, "--json")?));
            }
            "--chatgpt-json" => {
                chatgpt_path = Some(PathBuf::from(next_arg(args, &mut i, "--chatgpt-json")?));
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench seed`"),
        }
        i += 1;
    }

    if preset_arg.as_deref() == Some("all") {
        let dir = out_dir.unwrap_or_else(|| PathBuf::from("."));
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create output directory {}", dir.display()))?;

        for preset in [SeedPreset::OneK, SeedPreset::TenK, SeedPreset::HundredK] {
            let cfg = SeedConfig::from_preset(preset, seed);
            let stem = preset.file_stem();
            let p_json = dir.join(format!("{stem}.json"));
            let p_chatgpt = dir.join(format!("chatgpt_{stem}.json"));
            let p_sqlite = dir.join(format!("{stem}.sqlite"));

            let (c1, m1) = export_portable_json(cfg, &p_json)?;
            let _ = export_chatgpt_json(cfg, &p_chatgpt)?;
            let _ = seed_sqlite_database(cfg, &p_sqlite)?;
            println!(
                "Exported {stem} ({c1} chats, {m1} messages): {}, {}, {}",
                p_json.display(),
                p_chatgpt.display(),
                p_sqlite.display()
            );
        }
        return Ok(());
    }

    let (cfg, stem) = if let Some(total) = custom_messages {
        (
            SeedConfig::custom(seed, total, per_chat),
            format!("seed_{total}"),
        )
    } else {
        let preset = match preset_arg {
            Some(ref label) => SeedPreset::parse(label)?,
            None => SeedPreset::TenK,
        };
        let mut c = SeedConfig::from_preset(preset, seed);
        c.messages_per_conversation = per_chat;
        (c, preset.file_stem().to_owned())
    };

    if let Some(dir) = out_dir {
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create output directory {}", dir.display()))?;
        if json_path.is_none() {
            json_path = Some(dir.join(format!("{stem}.json")));
        }
        if chatgpt_path.is_none() {
            chatgpt_path = Some(dir.join(format!("chatgpt_{stem}.json")));
        }
        if sqlite_path.is_none() {
            sqlite_path = Some(dir.join(format!("{stem}.sqlite")));
        }
    }

    if sqlite_path.is_none() && json_path.is_none() && chatgpt_path.is_none() {
        bail!(
            "specify at least one destination (`--out-dir <DIR>`, `--sqlite <PATH>`, `--json <PATH>`, or `--chatgpt-json <PATH>`)"
        );
    }

    if let Some(ref path) = sqlite_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let (convs, msgs) = seed_sqlite_database(cfg, path)?;
        println!(
            "Seeded SQLite WAL+FTS5 database ({convs} conversations, {msgs} messages): {}",
            path.display()
        );
    }

    if let Some(ref path) = json_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let (convs, msgs) = export_portable_json(cfg, path)?;
        println!(
            "Exported portable Shale JSON ({convs} conversations, {msgs} messages): {}",
            path.display()
        );
    }

    if let Some(ref path) = chatgpt_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let (convs, msgs) = export_chatgpt_json(cfg, path)?;
        println!(
            "Exported ChatGPT archive JSON ({convs} conversations, {msgs} messages): {}",
            path.display()
        );
    }

    Ok(())
}

async fn cmd_mock_server(args: &[String]) -> Result<()> {
    let mut cfg = MockServerConfig::default();
    let mut host: IpAddr = IpAddr::from([127, 0, 0, 1]);
    let mut port: u16 = 11_499;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_mock_server_help();
                return Ok(());
            }
            "--host" => {
                let raw = next_arg(args, &mut i, "--host")?;
                host = raw
                    .parse::<IpAddr>()
                    .with_context(|| format!("invalid IP address '{raw}' for --host"))?;
            }
            "--port" => {
                let raw = next_arg(args, &mut i, "--port")?;
                port = raw
                    .parse::<u16>()
                    .with_context(|| format!("invalid port '{raw}' for --port"))?;
            }
            "--tps" => {
                cfg.tokens_per_sec = parse_next_f64(args, &mut i, "--tps")?.max(1.0);
            }
            "--ttft-ms" => {
                cfg.ttft_ms = parse_next_u64(args, &mut i, "--ttft-ms")?;
            }
            "--tokens" => {
                cfg.tokens_per_response = parse_next_usize(args, &mut i, "--tokens")?.max(1);
            }
            "--seed" => {
                cfg.seed = parse_u64_radix(next_arg(args, &mut i, "--seed")?)?;
            }
            "--burst-size" => {
                cfg.burst_size = parse_next_usize(args, &mut i, "--burst-size")?.max(1);
            }
            "--jitter" => {
                cfg.jitter_ratio = parse_next_f64(args, &mut i, "--jitter")?.clamp(0.0, 0.85);
            }
            "--emit-reasoning" => {
                cfg.emit_reasoning = true;
            }
            "--emit-tool-calls" => {
                cfg.emit_tool_calls = true;
            }
            "--fault" => {
                let raw = next_arg(args, &mut i, "--fault")?;
                cfg.fault_injection = MockFaultInjection::parse(raw)?;
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench mock-server`"),
        }
        i += 1;
    }

    cfg.bind_addr = SocketAddr::new(host, port);
    run_standalone_mock_server(cfg).await
}

fn cmd_working_set_probe(args: &[String]) -> Result<()> {
    let mut db_path: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("USAGE:\n    shale-bench working-set-probe --db <PATH>");
                return Ok(());
            }
            "--db" => {
                db_path = Some(PathBuf::from(next_arg(args, &mut i, "--db")?));
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench working-set-probe`"),
        }
        i += 1;
    }

    let path = db_path.context("missing required `--db <PATH>` for `working-set-probe`")?;
    let probe = run_working_set_probe(&path)?;
    let encoded =
        serde_json::to_string(&probe).context("failed to serialize working-set probe JSON")?;
    println!("{encoded}");
    Ok(())
}

fn cmd_compare(args: &[String]) -> Result<()> {
    let mut cfg = CompareConfig::default();
    let mut bin_overrides: HashMap<String, PathBuf> = HashMap::new();
    let mut arg_overrides: HashMap<String, Vec<String>> = HashMap::new();
    let mut out_csv: Option<PathBuf> = None;
    let mut out_md: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_compare_help();
                return Ok(());
            }
            "--apps" => {
                let raw = next_arg(args, &mut i, "--apps")?;
                cfg.apps = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(AppTargetSpec::parse_token)
                    .collect();
            }
            "--bin" => {
                let raw = next_arg(args, &mut i, "--bin")?;
                let Some((name, path)) = raw.split_once('=') else {
                    bail!("--bin expects `name=/path/to/binary`, got '{raw}'");
                };
                bin_overrides.insert(name.trim().to_owned(), PathBuf::from(path.trim()));
            }
            "--arg" => {
                let raw = next_arg(args, &mut i, "--arg")?;
                let Some((name, flag)) = raw.split_once('=') else {
                    bail!("--arg expects `name=flag`, got '{raw}'");
                };
                arg_overrides
                    .entry(name.trim().to_owned())
                    .or_default()
                    .push(flag.to_owned());
            }
            "--runs" => {
                cfg.runs = parse_next_usize(args, &mut i, "--runs")?.max(1);
            }
            "--settle-ms" => {
                cfg.settle_ms = parse_next_u64(args, &mut i, "--settle-ms")?;
            }
            "--startup-timeout-ms" => {
                cfg.startup_timeout_ms = parse_next_u64(args, &mut i, "--startup-timeout-ms")?;
            }
            "--dataset" => {
                let raw = next_arg(args, &mut i, "--dataset")?;
                cfg.dataset = CompareDataset::parse(raw)?;
            }
            "--seed" => {
                cfg.seed = parse_u64_radix(next_arg(args, &mut i, "--seed")?)?;
            }
            "--mode" => {
                let raw = next_arg(args, &mut i, "--mode")?;
                cfg.mode = CompareRunMode::parse(raw)?;
            }
            "--drop-caches" => {
                let raw = next_arg(args, &mut i, "--drop-caches")?;
                cfg.cache_drop = CacheDropPolicy::parse(raw)?;
            }
            "--profile" => {
                let raw = next_arg(args, &mut i, "--profile")?;
                let Some((name, dir)) = raw.split_once('=') else {
                    bail!("--profile expects `name=/path/to/profile_dir`, got '{raw}'");
                };
                cfg.app_profiles
                    .insert(name.trim().to_owned(), PathBuf::from(dir.trim()));
            }
            "--warm-profile" => {
                cfg.mode = CompareRunMode::Warm;
            }
            "--strict" => {
                cfg.strict = true;
            }
            "--out" | "--out-csv" => {
                out_csv = Some(PathBuf::from(next_arg(args, &mut i, "--out")?));
            }
            "--out-md" => {
                out_md = Some(PathBuf::from(next_arg(args, &mut i, "--out-md")?));
            }
            unknown => bail!("unknown flag '{unknown}' for `shale-bench compare`"),
        }
        i += 1;
    }

    apply_target_overrides(&mut cfg.apps, &bin_overrides, &arg_overrides);

    let report = run_comparison(&cfg)?;
    println!("{}", format_compare_markdown(&report));

    if let Some(csv_path) = out_csv {
        let csv = format_compare_csv(&report);
        write_file_creating_parent(&csv_path, csv.as_bytes())?;
        println!("Wrote raw per-run comparison CSV to {}", csv_path.display());
    }
    if let Some(md_path) = out_md {
        let md = format_compare_markdown(&report);
        write_file_creating_parent(&md_path, md.as_bytes())?;
        println!("Wrote Markdown comparison report to {}", md_path.display());
    }

    Ok(())
}

fn write_file_creating_parent(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::write(path, bytes).with_context(|| format!("failed writing {}", path.display()))
}

fn next_arg<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Result<&'a str> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .with_context(|| format!("missing value after `{flag}`"))
}

fn parse_next_usize(args: &[String], index: &mut usize, flag: &str) -> Result<usize> {
    let raw = next_arg(args, index, flag)?;
    raw.parse::<usize>()
        .with_context(|| format!("invalid integer '{raw}' for `{flag}`"))
}

fn parse_next_u64(args: &[String], index: &mut usize, flag: &str) -> Result<u64> {
    let raw = next_arg(args, index, flag)?;
    parse_u64_radix(raw).with_context(|| format!("invalid u64 '{raw}' for `{flag}`"))
}

fn parse_next_f64(args: &[String], index: &mut usize, flag: &str) -> Result<f64> {
    let raw = next_arg(args, index, flag)?;
    raw.parse::<f64>()
        .with_context(|| format!("invalid float '{raw}' for `{flag}`"))
}

fn parse_u64_radix(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).with_context(|| format!("invalid hex integer '{raw}'"))
    } else {
        trimmed
            .parse::<u64>()
            .with_context(|| format!("invalid integer '{raw}'"))
    }
}

fn print_top_help() {
    println!(
        "shale-bench — Reproducible performance benchmark suite for Shale

USAGE:
    shale-bench <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
    ci            Run deterministic CI performance gates & generate BENCHMARKS.md / CSV
    soak          Run long-running memory & SQLite WAL stability soak benchmark
    seed          Generate deterministic 1k / 10k / 100k SQLite, JSON, & ChatGPT datasets
    mock-server   Run standalone OpenAI-compatible mock SSE server (default 80 tok/s)
    regression    Compare median latencies with another build of shale-bench on this machine
    compare       Run N cold launches & walk full child-process tree RSS/PSS across apps

Run `shale-bench <SUBCOMMAND> --help` for detailed subcommand options."
    );
}

fn print_soak_help() {
    println!(
        "USAGE:
    shale-bench soak [OPTIONS]

OPTIONS:
    --cycles <N>                  Total soak cycles to run [default: 500]
    --warmup <W>                  Warmup cycle anchor for post-warmup RSS delta [default: 50]
    --max-rss-growth-mib <MIB>    Max allowed post-warmup RSS growth in MiB [default: 15.0]
    --max-rss-growth-pct <PCT>    Max allowed post-warmup RSS growth percentage [default: 15.0]
    --max-wal-mib <MIB>           Max allowed SQLite WAL file size in MiB [default: 16.0]
    --sample-every <N>            Record an RSS & WAL trajectory sample every N cycles [default: 10]
    --tokens <N>                  Streamed tokens per mock SSE completion [default: 48]
    --tps <RATE>                  Mock SSE emission rate in tokens/sec [default: 4000]
    --ttft-ms <MS>                Mock SSE time-to-first-token latency in ms [default: 2]
    --knowledge-docs <N>          Local knowledge documents indexed for periodic RAG [default: 40]
    --seed <U64>                  Deterministic 64-bit PRNG seed
    --out <PATH>                  Write full JSON soak report & RSS/WAL trajectory
    --out-md <PATH>               Write Markdown soak stability & trajectory report
    --fail-on-budget              Exit non-zero if any stability budget fails (default)
    --no-fail                     Write reports and exit 0 even if budgets fail"
    );
}

fn print_ci_help() {
    println!(
        "USAGE:
    shale-bench ci [OPTIONS]

OPTIONS:
    --messages <N>          Scale benchmark corpus size (e.g. 10000 for fast smoke pass)
    --tree-messages <N>     Gate 1 ConversationTree node count [default: 10000]
    --fts-messages <N>      Gate 2 SQLite FTS5 message count [default: 100000]
    --rss-chats <N>         Gate 3 working-set loaded chats [default: 50]
    --rss-per-chat <N>      Gate 3 messages per loaded chat [default: 500]
    --arena-tps <RATE>      Gate 4 mock server tokens/sec per stream [default: 80]
    --arena-ttft-ms <MS>    Gate 4 mock server TTFT in ms [default: 40]
    --arena-tokens <N>      Gate 4 tokens per Arena column [default: 200]
    --binary <PATH>         Path to stripped release binary for Gate 5 (< 30 MB)
    --bench-binary <PATH>   Path to `shale-bench` binary for Gate 3 isolated probe
    --require-binary        Fail Gate 5 when release binary is absent
    --knowledge-docs <N>       Gate 7 local knowledge document count [default: 1000]
    --knowledge-top-k <K>      Gate 7 top-K cited passages per hybrid query [default: 8]
    --ui-scroll-steps <N>      Gate 8a fewest wheel frames [default: 300]
    --ui-scroll-rows <N>       Gate 8a fewest rows to scroll through [default: 2000]
    --ui-token-samples <N>     Gate 8b stream deltas into a new reply, half into long ones [default: 200]
    --ui-keystroke-samples <N> Gate 8c key events per draft length [default: 200]
    --latency-passes <N>       Repeats of Gates 2 and 8, fastest time per sample [default: 3]
    --skip-ui-gates            Report Gates 8a-8c as skipped, for unoptimized builds
    --app-gates                Enable Gate 9a/9b/9c real-binary cold-start, idle RSS & idle CPU
    --require-app-gates        Fail Gate 9 if display server or release binary is unavailable
    --app-runs <N>             Gate 9 isolated cold launches [default: 5]
    --app-settle-ms <MS>       Gate 9 settle wait before sampling idle RSS/CPU [default: 5000]
    --app-idle-cpu-ms <MS>     Gate 9 background idle CPU sample window [default: 2000]
    --app-startup-timeout-ms <MS> Gate 9 max wait for SHALE_BENCH_READY_FILE [default: 15000]
    --app-log-dir <DIR>        Keep the Gate 9 app output of each launch as DIR/run_<N>.log
    --seed <U64>               Deterministic 64-bit PRNG seed
    --out-md <PATH>            Write Markdown report (e.g. BENCHMARKS.md)
    --out-csv <PATH>           Write raw CSV gate metrics (e.g. bench_results.csv)
    --fail-on-budget           Exit non-zero if any gate exceeds budget"
    );
}

fn print_regression_help() {
    println!(
        "USAGE:
    shale-bench regression --baseline <PATH> [OPTIONS]
    shale-bench latency-samples [--messages <N>] [--out-json <PATH>]

`regression` runs `latency-samples` of both binaries in turn and exits non-zero if a median is
reliably slower than on the baseline.

OPTIONS:
    --baseline <PATH>         shale-bench binary to compare with, for example from main
    --candidate <PATH>        shale-bench binary to check [default: this binary]
    --rounds <N>              Runs of each binary [default: 5]
    --messages <N>            Corpus size of each run [default: 10000]
    --max-slowdown-pct <PCT>  Allowed slowdown of a median [default: 25]"
    );
}

fn print_seed_help() {
    println!(
        "USAGE:
    shale-bench seed [OPTIONS]

OPTIONS:
    --preset <1k|10k|100k|all>  Standard corpus preset [default: 10k]
    --messages <N>              Custom total message count
    --per-chat <M>              Messages per conversation [default: 50]
    --seed <U64>                Deterministic 64-bit PRNG seed
    --out-dir <DIR>             Export .json, chatgpt_*.json, and .sqlite into DIR
    --sqlite <PATH>             Export Shale SQLite WAL + FTS5 database to PATH
    --json <PATH>               Export portable Shale JSON corpus to PATH
    --chatgpt-json <PATH>       Export ChatGPT-format conversations.json to PATH"
    );
}

fn print_mock_server_help() {
    println!(
        "USAGE:
    shale-bench mock-server [OPTIONS]

OPTIONS:
    --host <IP>         Bind IP address [default: 127.0.0.1]
    --port <PORT>       Bind TCP port [default: 11499]
    --tps <RATE>        Average streamed tokens per second per request [default: 80]
    --ttft-ms <MS>      Time-to-first-token latency in milliseconds [default: 120]
    --tokens <N>        Default tokens streamed per response [default: 200]
    --burst-size <N>    Max tokens grouped per realistic decode burst [default: 3]
    --jitter <RATIO>    Deterministic inter-burst jitter ratio 0.0..0.85 [default: 0.35]
    --emit-reasoning    Emit delta.reasoning_content chunks before visible tokens
    --emit-tool-calls   Emit incremental delta.tool_calls fragments before completion
    --fault <MODE>      Fault injection: none | http-429 | http-500 | truncate-after=N
    --seed <U64>        Deterministic seed"
    );
}

fn print_compare_help() {
    println!(
        "USAGE:
    shale-bench compare [OPTIONS]

OPTIONS:
    --apps <LIST>               Comma-separated app names or name=/path/to/bin
                                [default: shale,cherry-studio,chatbox]
    --bin <NAME=PATH>           Explicit executable path override (repeatable)
    --arg <NAME=FLAG>           Extra command-line argument for NAME (repeatable)
    --dataset <SPEC>            Seeded dataset: none | 1k | 10k | 100k | custom:N | <PATH>
                                [default: 10k]
    --seed <U64>                Deterministic PRNG seed for generated datasets
    --profile <NAME=DIR>        Pre-imported profile directory cloned into NAME's run profile
                                (e.g. cherry-studio=./profiles/cherry-studio) (repeatable)
    --mode <both|cold|warm>     Launch phases to run & report side-by-side [default: both]
    --drop-caches <POLICY>      OS page-cache drop before cold runs: auto | never | require
                                [default: auto]
    --runs <N>                  Number of launches per phase per app [default: 20]
    --settle-ms <MS>            Idle settle delay before process-tree RSS walk [default: 5000]
    --startup-timeout-ms <MS>   Max startup readiness poll duration [default: 15000]
    --warm-profile              Deprecated alias for `--mode warm`
    --strict                    Fail if any requested application binary is not found
    --out <PATH>                Write 13-column per-run comparison CSV
    --out-md <PATH>             Write Markdown disclosure & side-by-side summary report"
    );
}
