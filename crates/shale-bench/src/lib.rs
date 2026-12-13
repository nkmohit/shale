//! Reproducible performance benchmark suite, deterministic seed corpus generator,
//! OpenAI-compatible mock SSE server, and cross-application process-tree comparison
//! harness for Shale.

pub mod budgets;
pub mod compare;
pub mod hardware;
pub mod knowledge;
pub mod mock_server;
pub mod runner;
pub mod seed;
pub mod stats;

pub use budgets::{CiBudgets, DesktopBudgets, GateMeasurement, GateStatus};
pub use compare::{
    AppComparisonSummary, AppTargetSpec, COMPARE_CSV_HEADER, CompareConfig, CompareReport,
    CompareRunRow, format_compare_csv, format_compare_markdown, run_comparison,
};
pub use hardware::{
    HardwareInfo, ProcessTreeMemory, read_self_pss_kb, read_self_rss_kb,
    sample_process_tree_memory, terminate_process_tree,
};
pub use knowledge::{
    DEFAULT_KNOWLEDGE_BENCH_QUERIES, DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_KNOWLEDGE_TOP_K,
    KnowledgeBenchConfig, KnowledgeBenchDetail, KnowledgeCorpusSummary, KnowledgeDocKind,
    generate_knowledge_corpus, run_knowledge_gate,
};
pub use mock_server::{
    ArenaColumnStreamResult, ArenaThroughputReport, IncrementalSseParser, MOCK_ARENA_MODELS,
    MockServerConfig, MockServerHandle, consume_arena_streams, expected_response_tokens,
    run_standalone_mock_server, spawn_mock_server,
};
pub use runner::{CiRunConfig, CiSuiteReport, format_ci_csv, format_ci_markdown, run_ci_suite};
pub use seed::{
    BranchingTreeFixture, DEFAULT_FTS5_BENCH_QUERIES, DEFAULT_SEED, DeterministicRng,
    PortableSeedCorpus, SeedConfig, SeedPreset, SeededConversation, execute_fts5_search,
    export_chatgpt_json, export_portable_json, generate_corpus, generate_single_branching_tree,
    init_sqlite_schema, open_configured_sqlite, sanitize_fts5_query, seed_sqlite_database,
};
pub use stats::{SummaryStats, csv_escape, percentile_sorted};
