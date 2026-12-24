//! End-to-end integration tests for `shale-bench`:
//! - Deterministic seed corpus generation & `shale-store` SQLite FTS5 / JSON / ChatGPT exports
//! - 10,000-node branching `ConversationTree` load & depth-1,000 `switch_sibling`
//! - OpenAI-compatible `axum` mock SSE server, burst/jitter 8 ms coalescing, reasoning/tool_calls,
//!   fault injection, and real `shale-providers` + `shale-core::markdown` Arena pipeline
//! - Multi-process child-tree `VmRSS` + `smaps_rollup` `PSS` summation, honest cold-start
//!   verification (no ~50 ms fallback), and exact 13-column CSV schema
//! - Deterministic 14-gate CI benchmark suite runner & Markdown/CSV report generation

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use std::path::PathBuf;

use std::sync::Arc;

use std::time::{Duration, Instant};

use futures::StreamExt;

use serde_json::Value;

use shale_bench::{
    AppRuntimeGateOptions, AppTargetSpec, COMPARE_CSV_HEADER, CacheDropPolicy,
    ChatSwitchRssProbeResult, CiBudgets, CiRunConfig, CompareConfig, CompareDataset,
    CompareRunMode, DEFAULT_KNOWLEDGE_BENCH_QUERIES, DEFAULT_KNOWLEDGE_DOC_COUNT, DEFAULT_SEED,
    DesktopBudgets, GateStatus, KnowledgeBenchConfig, MOCK_ARENA_MODELS, MockFaultInjection,
    MockServerConfig, NativeLatencyHarnessConfig, NativeLatencyReport, PortableSeedCorpus,
    SeedConfig, bench_app_runtime_gates_with_binary, bench_headless_ui_gates,
    consume_arena_streams, execute_fts5_search, export_chatgpt_json, export_portable_json,
    format_ci_csv, format_ci_markdown, format_compare_csv, format_compare_markdown,
    format_native_latency_json, format_native_latency_markdown, generate_knowledge_corpus,
    generate_single_branching_tree, load_and_evaluate_capture_file, open_configured_sqlite,
    read_self_rss_kb, run_ci_suite, run_comparison, run_knowledge_gate,
    run_native_latency_with_binary, seed_sqlite_database, spawn_mock_server,
};
#[cfg(unix)]
use shale_bench::{LaunchPhase, ProfileDatasetStatus};

use shale_core::{
    ConversationId, ConversationTree, Message, ModelParams, ProviderConfig, ProviderId,
    ProviderKind,
};

use shale_providers::{ChatRequest, LlmProvider, OpenAiProvider, ProviderError};

use shale_store::{MemorySecretStore, SNIPPET_OPEN, Store};

use tempfile::TempDir;

use tokio_util::sync::CancellationToken;

mod ci_and_runtime_gates;
mod compare_harness;
mod seed_and_mock_server;

async fn stream_once_expect_err(base_url_v1: &str) -> ProviderError {
    let provider_cfg = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Fault Mock".to_owned(),
        base_url: base_url_v1.to_owned(),
        enabled: true,
        keychain_account: String::new(),
    };
    let provider = OpenAiProvider::new(&provider_cfg, None).expect("build provider");
    let msg = Message::user(ConversationId::new(), None, "trigger fault");
    let req = ChatRequest::new("shale-mock-alpha", vec![msg], ModelParams::default());
    match provider.stream_chat(req, CancellationToken::new()).await {
        Err(err) => err,
        Ok(mut stream) => {
            while let Some(item) = stream.next().await {
                if let Err(err) = item {
                    return err;
                }
            }
            panic!("expected provider error from fault-injected stream");
        }
    }
}
