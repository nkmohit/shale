//! Reproducible performance benchmark suite, deterministic seed corpus generator,
//! OpenAI-compatible mock SSE server, and cross-application process-tree comparison
//! harness for Shale.

pub mod budgets;
pub mod compare;
pub mod corpus;
pub mod engine_soak;
pub mod hardware;
pub mod html_export;
pub mod knowledge;
pub mod knowledge_scale;
pub mod mock_server;
pub mod native_latency;
pub mod regression;
pub mod runner;
pub mod seed;
pub mod soak;
pub mod stats;
pub mod ui_gates;

pub use budgets::{
    CiBudgets, DEFAULT_SOAK_MAX_RSS_GROWTH_MIB, DEFAULT_SOAK_MAX_RSS_GROWTH_PCT,
    DEFAULT_SOAK_MAX_WAL_MIB, DesktopBudgets, GateMeasurement, GateStatus, LatencyBucket,
    worst_bucket,
};
pub use compare::{
    AppComparisonSummary, AppTargetSpec, COMPARE_CSV_HEADER, CacheDropOutcome, CacheDropPolicy,
    CompareConfig, CompareDataset, CompareReport, CompareRunMode, CompareRunRow,
    IsolatedLaunchSpec, LaunchPhase, PhaseComparisonStats, ProfileDatasetStatus,
    attempt_drop_os_page_cache, build_isolated_launch_spec, candidate_paths_for_platform,
    format_compare_csv, format_compare_markdown, run_comparison,
};
pub use corpus::{
    Fts5QueryBucket, composer_draft, fts5_query_buckets, generate_mixed_thread, open_fence_reply,
};
pub use engine_soak::{
    EngineRegistryCounts, EngineSoakConfig, EngineSoakEvaluation, EngineSoakReport,
    EngineSoakSample, EngineSoakWorkload, MIN_ENGINE_SOAK_WARMUP, format_engine_soak_json,
    format_engine_soak_markdown, run_engine_soak,
};
pub use hardware::{
    HardwareInfo, ProcessTreeMemory, WindowsHardwareFields, current_process_rss_bytes,
    has_display_server, is_software_rasterizer_env, parse_proc_stat_cpu_ticks,
    parse_ps_cputime_secs, parse_windows_hardware_kv, parse_windows_process_cpu_table,
    parse_windows_process_table, parse_windows_working_set_kb, read_self_pss_kb, read_self_rss_kb,
    sample_process_tree_cpu_secs, sample_process_tree_memory, terminate_process_tree,
};
pub use html_export::bench_html_export;
pub use knowledge::{
    DEFAULT_KNOWLEDGE_BENCH_QUERIES, DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_KNOWLEDGE_TOP_K,
    KnowledgeBenchConfig, KnowledgeBenchDetail, KnowledgeCorpusSummary, KnowledgeDocKind,
    generate_knowledge_corpus, run_knowledge_gate,
};
pub use mock_server::{
    ArenaColumnStreamResult, ArenaThroughputReport, DEFAULT_BURST_SIZE, DEFAULT_JITTER_RATIO,
    IncrementalSseParser, MOCK_ARENA_MODELS, MockFaultInjection, MockServerConfig,
    MockServerHandle, compute_token_emit_offsets, consume_arena_streams, expected_response_tokens,
    run_standalone_mock_server, spawn_mock_server,
};
pub use native_latency::{
    DEFAULT_NATIVE_LATENCY_TIMEOUT_MS, MIN_CONTINUOUS_SCROLL_FRAMES, MIN_DISCRETE_SCROLL_SAMPLES,
    MIN_KEYSTROKE_SAMPLES, MIN_THREAD_MESSAGES, NativeLatencyBudgetEvaluation,
    NativeLatencyHarnessConfig, NativeLatencyMetrics, NativeLatencyReport, NativeLatencyVerdict,
    SCROLL_P50_LIMIT_EXPLANATION, SHALE_BENCH_LATENCY_CONFIG_ENV, SHALE_BENCH_LATENCY_OUT_ENV,
    SHALE_BENCH_READY_FILE_ENV, SLOW_RUN_FAILS_EXPLANATION, evaluate_native_latency_capture,
    format_native_latency_json, format_native_latency_markdown, load_and_evaluate_capture_file,
    run_native_latency_benchmark, run_native_latency_with_binary, scroll_p50_limit_ms,
};
pub use regression::{
    DEFAULT_MAX_SLOWDOWN_PCT, DEFAULT_REGRESSION_ROUNDS, LatencySamples, MetricComparison,
    RegressionConfig, RegressionReport, WORKLOAD_REVISION, format_regression_report,
    measure_latency_samples, run_regression_check,
};
pub use runner::{
    CiRunConfig, CiSuiteReport, WorkingSetProbeResult, format_ci_csv, format_ci_markdown,
    release_binary_candidates, resolve_bench_binary, run_ci_suite, run_working_set_probe,
};
pub use seed::{
    BranchingTreeFixture, DEFAULT_FTS5_BENCH_QUERIES, DEFAULT_SEED, DeterministicRng,
    PortableSeedCorpus, SeedConfig, SeedPreset, SeededConversation, execute_fts5_search,
    export_chatgpt_json, export_portable_json, generate_corpus, generate_single_branching_tree,
    init_sqlite_schema, open_configured_sqlite, open_shale_store, sanitize_fts5_query,
    seed_sqlite_database,
};
pub use soak::{
    DEFAULT_SOAK_CYCLES, DEFAULT_SOAK_WARMUP, SoakBudgetEvaluation, SoakConfig, SoakReport,
    SoakSample, SoakWorkloadStats, format_soak_json, format_soak_markdown, linear_regression_slope,
    run_soak_benchmark,
};
pub use stats::{SummaryStats, csv_escape, fastest_per_sample, percentile_sorted};
pub use ui_gates::{
    AppRuntimeGateOptions, ChatSwitchRssProbeResult, UiGateReport, bench_app_runtime_gates,
    bench_app_runtime_gates_with_binary, bench_headless_ui_gates, run_chat_switch_rss_probe,
};
