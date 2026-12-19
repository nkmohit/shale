//! Deterministic 1,000-document local knowledge corpus generator and
//! Gate 7 hybrid BM25 + on-device vector search benchmark.
//!
//! Generates a realistic multi-format local workspace (Markdown docs, Rust and
//! TypeScript source files, and plain-text engineering notes) seeded via
//! `SplitMix64` ([`DeterministicRng`]), indexes it into [`shale_store::Store`],
//! records indexing throughput (`docs/sec` and total `ms`), and evaluates 30
//! varied hybrid semantic queries against the `p50 < 200 ms` budget.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_store::{MemorySecretStore, Store};
use tempfile::TempDir;

use crate::budgets::{GateMeasurement, GateStatus};
use crate::seed::{DEFAULT_SEED, DeterministicRng};
use crate::stats::SummaryStats;

/// Default document count for Gate 7 local knowledge base benchmarking.
pub const DEFAULT_KNOWLEDGE_DOC_COUNT: usize = 1_000;

/// Default `top_k` passages requested per hybrid knowledge query.
pub const DEFAULT_KNOWLEDGE_TOP_K: usize = 8;

/// Salt mixed into the caller seed so knowledge corpus generation is independent
/// from conversation corpus streams while remaining 100% deterministic.
const KNOWLEDGE_SEED_SALT: u64 = 0x4B4E_4F57_4C45_4447;

/// Document format categories synthesized into the local knowledge corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KnowledgeDocKind {
    Markdown,
    Rust,
    TypeScript,
    PlainText,
}

impl KnowledgeDocKind {
    /// File extension (without leading dot) recognized by `shale_store` indexing.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Rust => "rs",
            Self::TypeScript => "ts",
            Self::PlainText => "txt",
        }
    }

    /// Deterministic distribution across 4 realistic local workspace formats:
    /// 30% Markdown, 30% Rust, 20% TypeScript, 20% plain-text notes.
    #[must_use]
    const fn for_doc_index(idx: usize) -> Self {
        match idx % 10 {
            0 | 4 | 8 => Self::Markdown,
            1 | 5 | 9 => Self::Rust,
            2 | 6 => Self::TypeScript,
            _ => Self::PlainText,
        }
    }
}

/// Summary of a generated local knowledge corpus on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeCorpusSummary {
    pub total_docs: usize,
    pub markdown_docs: usize,
    pub rust_docs: usize,
    pub typescript_docs: usize,
    pub plaintext_docs: usize,
    pub total_bytes: u64,
    pub total_lines: usize,
}

/// Configuration for running Gate 7 (Local Knowledge Base Hybrid Search).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeBenchConfig {
    pub seed: u64,
    pub doc_count: usize,
    pub top_k: usize,
    pub budget_p50_ms: f64,
    #[serde(default = "default_knowledge_budget_p95_ms")]
    pub budget_p95_ms: f64,
}

const fn default_knowledge_budget_p95_ms() -> f64 {
    250.0
}

impl Default for KnowledgeBenchConfig {
    fn default() -> Self {
        Self {
            seed: DEFAULT_SEED,
            doc_count: DEFAULT_KNOWLEDGE_DOC_COUNT,
            top_k: DEFAULT_KNOWLEDGE_TOP_K,
            budget_p50_ms: 200.0,
            budget_p95_ms: default_knowledge_budget_p95_ms(),
        }
    }
}

/// Detailed indexing and retrieval telemetry emitted alongside Gate 7.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeBenchDetail {
    pub doc_count: usize,
    pub files_indexed: usize,
    pub files_skipped: usize,
    pub chunks_written: usize,
    pub index_elapsed_ms: f64,
    pub index_docs_per_sec: f64,
    pub index_chunks_per_sec: f64,
    pub corpus_bytes: u64,
    pub db_bytes: u64,
    pub query_count: usize,
    pub queries_with_hits: usize,
    pub total_passages_returned: usize,
    pub markdown_docs: usize,
    pub rust_docs: usize,
    pub typescript_docs: usize,
    pub plaintext_docs: usize,
    pub query_latency_ms: SummaryStats,
}

/// 30 varied hybrid BM25 + on-device vector semantic queries spanning exact
/// identifiers, natural-language architectural questions, cross-format lookups,
/// and morphological / trigram-heavy developer prompts.
pub const DEFAULT_KNOWLEDGE_BENCH_QUERIES: [&str; 30] = [
    // Exact technical & systems queries
    "sqlite wal checkpoint busy_timeout pragma",
    "fts5 porter unicode61 bm25 ranking triggers",
    "reciprocal rank fusion cosine similarity quantized embedding",
    "conversation tree switch_sibling ancestor preferred leaf",
    "gpui virtualized scroll frame pacing 120fps",
    "sse incremental utf8 parser frame coalescing 8ms",
    "mcp stdio jsonrpc tool timeout sandbox",
    "os keychain secret store zeroize api key",
    // Natural-language semantic questions
    "how does incremental content hashing skip unchanged local files during indexing",
    "why avoid cloning large message buffers while streaming four arena columns",
    "best way to keep database writes responsive under concurrent background search",
    "how are line numbered source citations preserved when chunking long documents",
    "what prevents symlink traversal loops when scanning user knowledge directories",
    "how to bound memory growth with twenty five thousand loaded chat messages",
    "strategies for cancelling in flight provider http streams without leaking sockets",
    "how does keyboard shortcut dispatch separate modal command palette from editor focus",
    // Rust & TypeScript symbol / code-centric queries
    "ChunkWindowOverlap split_boundary heading_anchor",
    "StreamingCoalescer flush_interval_ms token_delta",
    "ConversationDagNode sibling_index active_branch",
    "useVirtualizedTimeline overscanRows measureHeight",
    "createHybridRetriever rrfScore citationRange",
    "KeychainVaultAdapter rotateCredential redactLogs",
    "McpTransportSupervisor stderrRingBuffer cancelToken",
    "SqliteMigrationRunner schemaVersion transactionalUpgrade",
    // Operational runbooks, incident notes & cross-cutting queries
    "recovering from stalled wal growth after unexpected power loss",
    "troubleshooting slow cold launch latency on linux vulkan workstations",
    "exporting chatgpt compatible conversation trees without dropping sibling branches",
    "validating deterministic benchmark seeds across x86_64 and arm64 hosts",
    "diagnosing high tail latency during hybrid vector fallback scan",
    "auditing local telemetry privacy with zero outbound network calls",
];

struct KnowledgeDomain {
    slug: &'static str,
    title: &'static str,
    subsystem: &'static str,
    rust_type: &'static str,
    ts_symbol: &'static str,
    keywords: &'static [&'static str],
    summary: &'static str,
    mechanism: &'static str,
    failure_mode: &'static str,
    mitigation: &'static str,
}

const DOMAINS: &[KnowledgeDomain] = &[
    KnowledgeDomain {
        slug: "sqlite_wal",
        title: "SQLite WAL Concurrency and Checkpoint Hygiene",
        subsystem: "storage-engine",
        rust_type: "SqliteMigrationRunner",
        ts_symbol: "inspectWalHealth",
        keywords: &[
            "sqlite",
            "wal",
            "checkpoint",
            "busy_timeout",
            "pragma",
            "mmap_size",
            "schemaVersion",
            "transactionalUpgrade",
        ],
        summary: "Write-ahead logging isolates concurrent readers from single-writer transactions so local search remains responsive during background indexing.",
        mechanism: "Configure synchronous=NORMAL, cache_size=-64000, temp_store=MEMORY, and periodic PASSIVE checkpoints so WAL segments stay bounded after batch commits.",
        failure_mode: "Long-lived read snapshots prevent WAL truncation and can cause stalled WAL growth after unexpected power loss or heavy ingestion.",
        mitigation: "Keep read transactions short, run incremental schema migrations transactionally, and invoke FTS5 optimize after bulk chunk writes.",
    },
    KnowledgeDomain {
        slug: "fts5_hybrid",
        title: "FTS5 BM25 and On-Device Vector Hybrid Retrieval",
        subsystem: "knowledge-retrieval",
        rust_type: "HybridIndexPlanner",
        ts_symbol: "createHybridRetriever",
        keywords: &[
            "fts5",
            "porter",
            "unicode61",
            "bm25",
            "reciprocal",
            "rank",
            "fusion",
            "cosine",
            "similarity",
            "quantized",
            "embedding",
            "rrfScore",
            "citationRange",
        ],
        summary: "Combining external-content FTS5 BM25 lexical scoring with 256-dimensional quantized feature-hashed vectors handles both exact symbols and morphological paraphrases offline.",
        mechanism: "Stage 1 gathers conjunctive and relaxed disjunctive BM25 candidates; Stage 2 runs cosine similarity scans over quantized int8 vectors; Stage 3 merges rankings via Reciprocal Rank Fusion.",
        failure_mode: "Unfiltered fallback vector scans over tens of thousands of chunks can elevate tail latency during broad natural-language queries.",
        mitigation: "Cap full vector scans at the configured chunk threshold, bound fallback rows, and filter pure-vector hits below minimum cosine similarity.",
    },
    KnowledgeDomain {
        slug: "chunking_citations",
        title: "Line-Aware Document Chunking and Source Citations",
        subsystem: "knowledge-ingestion",
        rust_type: "ChunkWindowOverlap",
        ts_symbol: "formatCitedPassage",
        keywords: &[
            "chunking",
            "split_boundary",
            "heading_anchor",
            "citations",
            "start_line",
            "end_line",
            "overlap",
            "excerpt",
        ],
        summary: "Documents are segmented into overlapping 35-to-60 line windows anchored on Markdown headings or blank lines while preserving exact 1-indexed line spans.",
        mechanism: "Each chunk stores its forward-slash relative path, inclusive start_line and end_line coordinates, and UTF-8 safe truncated excerpts for inline bracketed citations.",
        failure_mode: "Minified single-line bundles can exceed character budgets or split multi-byte Unicode scalar values if sliced by raw byte offset.",
        mitigation: "Enforce character-boundary truncation, skip oversized or binary files, and retain an 8-line overlap so definitions straddling boundaries stay searchable.",
    },
    KnowledgeDomain {
        slug: "incremental_hashing",
        title: "Incremental Content Hashing and Safe Directory Traversal",
        subsystem: "workspace-scanner",
        rust_type: "IncrementalFileScanner",
        ts_symbol: "diffIndexedManifest",
        keywords: &[
            "incremental",
            "content_hash",
            "unchanged",
            "symlink",
            "traversal",
            "skip_dirs",
            "pruning",
            "manifest",
        ],
        summary: "Deterministic 128-bit content hashes let repeated folder scans skip untouched files in microseconds while atomically replacing modified documents and pruning deleted paths.",
        mechanism: "The walker inspects symlink_metadata before descending, rejects symlinks to prevent traversal loops, and skips build artifacts such as target, node_modules, and .git.",
        failure_mode: "Cyclic symlinks or stale directory entries could trap recursive indexing or leave orphaned chunks in the FTS5 virtual table.",
        mitigation: "Canonicalize root directories once at registration, ignore symlink entries, and delete chunk rows inside the same transaction as document pruning.",
    },
    KnowledgeDomain {
        slug: "conversation_dag",
        title: "Non-Destructive Branching Conversation Tree",
        subsystem: "core-tree",
        rust_type: "ConversationDagNode",
        ts_symbol: "resolveActiveBranch",
        keywords: &[
            "conversation",
            "tree",
            "switch_sibling",
            "ancestor",
            "preferred",
            "leaf",
            "sibling_index",
            "active_branch",
        ],
        summary: "Every edited prompt or regenerated reply forms a sibling branch inside an acyclic message DAG instead of overwriting prior turns.",
        mechanism: "Reconstructing the tree validates acyclicity in O(N) time and updates ancestor preferred-child pointers during switch_sibling in O(depth) time.",
        failure_mode: "Quadratic ancestor scans or cycle checks degrade load latency when opening threads with ten thousand branching messages.",
        mitigation: "Maintain compact child index tables, cache active leaf descent paths, and benchmark depth-1000 branch switches continuously in CI.",
    },
    KnowledgeDomain {
        slug: "gpui_virtualized",
        title: "GPU Virtualized Message List and 120 FPS Frame Pacing",
        subsystem: "render-ui",
        rust_type: "VirtualizedTimelineState",
        ts_symbol: "useVirtualizedTimeline",
        keywords: &[
            "gpui",
            "virtualized",
            "scroll",
            "frame",
            "pacing",
            "120fps",
            "overscanRows",
            "measureHeight",
            "vulkan",
        ],
        summary: "Only visible viewport messages plus a small overscan window are laid out and painted per frame so 10,000-message chats stay under 8.3 ms per frame.",
        mechanism: "Cache measured Markdown block heights by content revision, recycle layout slabs on scroll, and decouple token coalescing from full-thread re-layout.",
        failure_mode: "Software Vulkan fallback or uncached syntax highlighting during rapid wheel scrolling introduces cold-launch stalls and frame drops.",
        mitigation: "Pre-warm glyph atlases, isolate expensive syntax parsing per visible code fence, and report hardware versus software rasterizer disclosure.",
    },
    KnowledgeDomain {
        slug: "arena_streaming",
        title: "4-Way Parallel Arena SSE Streaming and Frame Coalescing",
        subsystem: "provider-stream",
        rust_type: "StreamingCoalescer",
        ts_symbol: "mergeArenaDeltaFrames",
        keywords: &[
            "sse",
            "incremental",
            "utf8",
            "parser",
            "coalescing",
            "8ms",
            "flush_interval_ms",
            "token_delta",
            "arena",
            "cancelling",
        ],
        summary: "Four parallel provider SSE streams feed an incremental UTF-8 line parser and 8 ms coalescer so UI updates stay smooth without cloning full response buffers.",
        mechanism: "Append raw delta slices in place, coalesce rapid token arrivals into bounded 8 ms paint windows, and propagate cancellation tokens to abort sockets cleanly.",
        failure_mode: "Split multi-byte UTF-8 characters across TCP frames or unbounded per-token string clones waste CPU and risk dropped tokens.",
        mitigation: "Buffer incomplete UTF-8 sequences inside the incremental decoder, verify exact byte reconstruction, and drop idle HTTP streams immediately on cancel.",
    },
    KnowledgeDomain {
        slug: "mcp_sandbox",
        title: "MCP Stdio and Streamable HTTP Tool Execution Sandbox",
        subsystem: "mcp-runtime",
        rust_type: "McpTransportSupervisor",
        ts_symbol: "dispatchToolInvocation",
        keywords: &[
            "mcp",
            "stdio",
            "jsonrpc",
            "tool",
            "timeout",
            "sandbox",
            "stderrRingBuffer",
            "cancelToken",
        ],
        summary: "Model Context Protocol servers run under supervised child process management with strict per-call timeouts, bounded stderr ring buffers, and explicit user approval.",
        mechanism: "Frame JSON-RPC 2.0 messages over newline-delimited stdio or streamable HTTP, correlate request IDs, and terminate runaway tool trees on cancellation.",
        failure_mode: "Unbounded child stderr output or orphaned subprocess groups can stall pipes and leak system memory across repeated tool runs.",
        mitigation: "Drain stderr asynchronously into a fixed ring buffer, enforce per-tool execution deadlines, and send SIGTERM before escalating to process-group cleanup.",
    },
    KnowledgeDomain {
        slug: "keychain_vault",
        title: "OS Keychain Secret Isolation and Log Redaction",
        subsystem: "security-vault",
        rust_type: "KeychainVaultAdapter",
        ts_symbol: "maskCredentialPreview",
        keywords: &[
            "keychain",
            "secret",
            "store",
            "zeroize",
            "api",
            "key",
            "rotateCredential",
            "redactLogs",
        ],
        summary: "Provider API keys and MCP credentials stay inside OS-native keychains rather than SQLite tables, with structured tracing filters redacting Authorization headers.",
        mechanism: "Route secret lookup through the SecretStore trait, wrap in-memory keys in zeroizing wrappers, and fall back to an ephemeral in-memory store only in headless tests.",
        failure_mode: "Debug error formatting or accidental SQLite serialization could leak bearer tokens into crash logs or portable workspace exports.",
        mitigation: "Implement custom Debug formatting for credential types, strip secrets during export, and validate zero secret leakage in automated test suites.",
    },
    KnowledgeDomain {
        slug: "working_set_memory",
        title: "Bounded Working-Set Memory and Process-Tree RSS Accounting",
        subsystem: "memory-budget",
        rust_type: "WorkingSetBudgetGuard",
        ts_symbol: "sampleResidentMemory",
        keywords: &[
            "memory",
            "footprint",
            "working_set",
            "rss",
            "pss",
            "twenty",
            "five",
            "thousand",
            "eviction",
        ],
        summary: "Holding twenty-five thousand loaded messages across fifty conversations plus an active WAL handle stays well below the 250 MB resident memory budget.",
        mechanism: "Store compact UTF-8 message strings without duplicate DOM trees, intern repeated model identifiers, and measure full child process-tree RSS and PSS.",
        failure_mode: "Retaining full parsed ASTs or uncompacted attachment previews for inactive conversations inflates resident memory over multi-hour sessions.",
        mitigation: "Evict parsed Markdown caches for background chats, stream exports directly to buffered files, and track RSS deltas across benchmark runs.",
    },
    KnowledgeDomain {
        slug: "keyboard_routing",
        title: "Modal Command Palette and Keyboard Shortcut Dispatch",
        subsystem: "input-dispatch",
        rust_type: "KeybindingFocusRouter",
        ts_symbol: "resolveShortcutScope",
        keywords: &[
            "keyboard", "shortcut", "dispatch", "modal", "command", "palette", "editor", "focus",
        ],
        summary: "Deterministic focus scopes separate global command palette bindings from multi-line composer editing and branch-navigation hotkeys.",
        mechanism: "Evaluate active modal layer first, then focused pane bindings, then workspace defaults so Escape always unwinds overlays before clearing composer text.",
        failure_mode: "Leaking global shortcuts while typing inside search inputs or modal dialogs triggers accidental conversation switches or premature submissions.",
        mitigation: "Tag every action with explicit focus predicates, consume handled keystrokes cleanly, and cover focus precedence with state-machine unit tests.",
    },
    KnowledgeDomain {
        slug: "portable_exports",
        title: "Deterministic Portable JSON and ChatGPT Archive Exports",
        subsystem: "interop-io",
        rust_type: "ArchiveExportPipeline",
        ts_symbol: "serializeBranchMapping",
        keywords: &[
            "exporting",
            "chatgpt",
            "compatible",
            "conversation",
            "trees",
            "sibling",
            "branches",
            "deterministic",
        ],
        summary: "Conversations round-trip cleanly to portable JSON and ChatGPT archive formats while preserving every non-destructive sibling branch and active leaf pointer.",
        mechanism: "Emit a synthetic root node with ordered child arrays, stream conversations sequentially through buffered writers, and sort map keys deterministically.",
        failure_mode: "Flattening only the active path discards alternate assistant generations and breaks reproducible import comparisons across desktop clients.",
        mitigation: "Serialize the full parent-to-children mapping graph, validate root invariants on import, and test byte-for-byte export determinism.",
    },
    KnowledgeDomain {
        slug: "benchmark_determinism",
        title: "Reproducible Cross-Platform Benchmark Seeds and Telemetry",
        subsystem: "perf-harness",
        rust_type: "SplitMixSeedStream",
        ts_symbol: "computePercentileStats",
        keywords: &[
            "deterministic",
            "benchmark",
            "seeds",
            "x86_64",
            "arm64",
            "telemetry",
            "privacy",
            "offline",
            "outbound",
        ],
        summary: "Platform-independent SplitMix64 seeding and fixed epoch timestamps produce identical corpora across x86_64 and arm64 machines with zero outbound network calls.",
        mechanism: "Mix domain-specific 64-bit salts into the root seed, bind mock HTTP servers strictly to 127.0.0.1, and report p50, p95, p99, and max latencies honestly.",
        failure_mode: "Wall-clock timestamps, HashMap iteration order, or external network dependencies cause flaky CI regressions and unreproducible benchmark tables.",
        mitigation: "Use BTreeMap for ordered serialization, keep all telemetry strictly local, and gate CI builds with explicit `--fail-on-budget` exit codes.",
    },
];

const SUBDIRS_MD: &[&str] = &["docs/architecture", "rfcs", "runbooks", "docs/guides"];
const SUBDIRS_RS: &[&str] = &[
    "crates/core/src",
    "crates/store/src",
    "crates/render/src",
    "crates/net/src",
];
const SUBDIRS_TS: &[&str] = &["web/components", "web/hooks", "web/workers", "web/lib"];
const SUBDIRS_TXT: &[&str] = &["notes/architecture", "notes/incidents", "notes/reviews"];

const ENVIRONMENTS: &[&str] = &[
    "linux-x86_64",
    "macos-arm64",
    "windows-x86_64",
    "ci-headless-vm",
];

const SEVERITIES: &[&str] = &["low", "medium", "high", "critical"];

/// Deterministically generates `doc_count` realistic local documents under `root_dir`
/// spanning Markdown (`.md`), Rust (`.rs`), TypeScript (`.ts`), and plain-text notes (`.txt`).
///
/// The output is byte-for-byte reproducible for a given `(seed, doc_count)`.
pub fn generate_knowledge_corpus(
    root_dir: &Path,
    seed: u64,
    doc_count: usize,
) -> Result<KnowledgeCorpusSummary> {
    if doc_count == 0 {
        bail!("knowledge corpus doc_count must be >= 1");
    }

    fs::create_dir_all(root_dir).with_context(|| {
        format!(
            "failed to create knowledge corpus root {}",
            root_dir.display()
        )
    })?;

    // Pre-create subdirectories once so file creation stays fast across 1,000+ documents.
    for dir in SUBDIRS_MD
        .iter()
        .chain(SUBDIRS_RS.iter())
        .chain(SUBDIRS_TS.iter())
        .chain(SUBDIRS_TXT.iter())
    {
        fs::create_dir_all(root_dir.join(dir))
            .with_context(|| format!("failed to create corpus subdirectory '{dir}'"))?;
    }

    let mut rng = DeterministicRng::new(seed ^ KNOWLEDGE_SEED_SALT);
    let mut summary = KnowledgeCorpusSummary {
        total_docs: 0,
        markdown_docs: 0,
        rust_docs: 0,
        typescript_docs: 0,
        plaintext_docs: 0,
        total_bytes: 0,
        total_lines: 0,
    };

    for idx in 0..doc_count {
        let kind = KnowledgeDocKind::for_doc_index(idx);
        let primary_idx = (idx + rng.next_usize(DOMAINS.len())) % DOMAINS.len();
        let secondary_idx = (primary_idx + 1 + rng.next_usize(DOMAINS.len() - 1)) % DOMAINS.len();
        let primary = &DOMAINS[primary_idx];
        let secondary = &DOMAINS[secondary_idx];

        let (subdir, content) = match kind {
            KnowledgeDocKind::Markdown => {
                summary.markdown_docs += 1;
                let dir = pick(&mut rng, SUBDIRS_MD, &"docs/architecture");
                let text = render_markdown_doc(&mut rng, idx, primary, secondary);
                (*dir, text)
            }
            KnowledgeDocKind::Rust => {
                summary.rust_docs += 1;
                let dir = pick(&mut rng, SUBDIRS_RS, &"crates/core/src");
                let text = render_rust_doc(&mut rng, idx, primary, secondary);
                (*dir, text)
            }
            KnowledgeDocKind::TypeScript => {
                summary.typescript_docs += 1;
                let dir = pick(&mut rng, SUBDIRS_TS, &"web/lib");
                let text = render_typescript_doc(&mut rng, idx, primary, secondary);
                (*dir, text)
            }
            KnowledgeDocKind::PlainText => {
                summary.plaintext_docs += 1;
                let dir = pick(&mut rng, SUBDIRS_TXT, &"notes/architecture");
                let text = render_plaintext_doc(&mut rng, idx, primary, secondary);
                (*dir, text)
            }
        };

        let filename = format!("{}_{idx:04}.{}", primary.slug, kind.extension());
        let file_path = root_dir.join(subdir).join(filename);
        fs::write(&file_path, content.as_bytes()).with_context(|| {
            format!(
                "failed writing synthetic knowledge document {}",
                file_path.display()
            )
        })?;

        summary.total_docs += 1;
        summary.total_bytes += content.len() as u64;
        summary.total_lines += content.lines().count();
    }

    Ok(summary)
}

/// Runs Benchmark Gate 7: generates a temporary local corpus (`config.doc_count` docs),
/// indexes it into [`Store`], records indexing throughput (`docs/sec` & total `ms`),
/// executes 30 varied hybrid BM25+vector semantic queries, and evaluates `p50 < budget_p50_ms`.
///
/// The temporary corpus and SQLite database live inside a [`TempDir`] and are
/// automatically removed when this function returns.
pub fn run_knowledge_gate(
    config: &KnowledgeBenchConfig,
) -> Result<(GateMeasurement, KnowledgeBenchDetail)> {
    if config.doc_count == 0 {
        bail!("Gate 7 knowledge doc_count must be >= 1");
    }
    let top_k = config.top_k.max(1);

    let temp_dir =
        TempDir::new().context("failed to create temporary directory for Gate 7 knowledge base")?;
    let corpus_dir = temp_dir.path().join("corpus");
    let db_path = temp_dir.path().join("shale_knowledge_bench.sqlite");

    let corpus_summary = generate_knowledge_corpus(&corpus_dir, config.seed, config.doc_count)?;

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))
        .context("failed to open temporary SQLite Store for Gate 7")?;

    let folder = store
        .add_knowledge_folder("bench-knowledge-corpus", &corpus_dir)
        .context("failed to register knowledge folder for Gate 7")?;

    let index_start = Instant::now();
    let index_stats = store
        .index_knowledge_folder(&folder.id)
        .context("failed to index knowledge corpus for Gate 7")?;
    let index_elapsed_ms = index_start.elapsed().as_secs_f64() * 1_000.0;
    let index_elapsed_secs = (index_elapsed_ms / 1_000.0).max(1e-9);
    let index_docs_per_sec = (index_stats.files_indexed as f64) / index_elapsed_secs;
    let index_chunks_per_sec = (index_stats.chunks_written as f64) / index_elapsed_secs;

    // 3 warmup queries to populate SQLite page cache and prepared statement caches.
    for &query in DEFAULT_KNOWLEDGE_BENCH_QUERIES.iter().take(3) {
        let res = store
            .query_knowledge(None, query, top_k)
            .with_context(|| format!("warmup knowledge query failed: '{query}'"))?;
        std::hint::black_box(res.passages.len());
    }

    // 30 measured varied hybrid BM25 + vector semantic queries.
    let mut query_samples_ms = Vec::with_capacity(DEFAULT_KNOWLEDGE_BENCH_QUERIES.len());
    let mut queries_with_hits = 0usize;
    let mut total_passages_returned = 0usize;
    let mut citations_valid = true;

    for &query in &DEFAULT_KNOWLEDGE_BENCH_QUERIES {
        let t0 = Instant::now();
        let res = store
            .query_knowledge(None, query, top_k)
            .with_context(|| format!("measured knowledge query failed: '{query}'"))?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

        if !res.passages.is_empty() {
            queries_with_hits += 1;
            total_passages_returned += res.passages.len();
            for passage in &res.passages {
                if passage.relative_path.is_empty()
                    || passage.start_line == 0
                    || passage.end_line < passage.start_line
                {
                    citations_valid = false;
                }
            }
        }

        std::hint::black_box(res);
        query_samples_ms.push(elapsed_ms);
    }

    let db_bytes = fs::metadata(&db_path).map_or(0, |m| m.len())
        + fs::metadata(temp_dir.path().join("shale_knowledge_bench.sqlite-wal"))
            .map_or(0, |m| m.len());
    let db_mb = (db_bytes as f64) / (1024.0 * 1024.0);

    // Explicitly close SQLite connection before TempDir cleanup.
    drop(store);
    drop(temp_dir);

    let stats = SummaryStats::from_samples(&query_samples_ms);
    let indexing_complete =
        index_stats.files_indexed == config.doc_count && index_stats.chunks_written > 0;
    let status = if indexing_complete && queries_with_hits > 0 && citations_valid {
        GateMeasurement::evaluate_p50_and_p95(
            stats.p50,
            config.budget_p50_ms,
            stats.p95,
            config.budget_p95_ms,
        )
    } else {
        GateStatus::Fail
    };

    let detail = KnowledgeBenchDetail {
        doc_count: corpus_summary.total_docs,
        files_indexed: index_stats.files_indexed,
        files_skipped: index_stats.files_skipped,
        chunks_written: index_stats.chunks_written,
        index_elapsed_ms,
        index_docs_per_sec,
        index_chunks_per_sec,
        corpus_bytes: corpus_summary.total_bytes,
        db_bytes,
        query_count: DEFAULT_KNOWLEDGE_BENCH_QUERIES.len(),
        queries_with_hits,
        total_passages_returned,
        markdown_docs: corpus_summary.markdown_docs,
        rust_docs: corpus_summary.rust_docs,
        typescript_docs: corpus_summary.typescript_docs,
        plaintext_docs: corpus_summary.plaintext_docs,
        query_latency_ms: stats,
    };

    let gate = GateMeasurement {
        gate_id: "gate7_knowledge_hybrid_search".to_owned(),
        title: "Knowledge Base Hybrid Search".to_owned(),
        workload: format!(
            "{} local docs ({} chunks), {} hybrid BM25+vector queries (`top_k={top_k}`)",
            detail.files_indexed, detail.chunks_written, detail.query_count
        ),
        unit: "ms".to_owned(),
        budget_label: format!(
            "p50 < {:.1} ms & p95 < {:.1} ms",
            config.budget_p50_ms, config.budget_p95_ms
        ),
        budget_limit: config.budget_p95_ms,
        stats: Some(stats),
        status,
        notes: format!(
            "indexed {} docs ({} chunks) in {:.1} ms ({:.1} docs/s); {}/{} queries returned {} cited passages; DB {:.1} MiB",
            detail.files_indexed,
            detail.chunks_written,
            detail.index_elapsed_ms,
            detail.index_docs_per_sec,
            detail.queries_with_hits,
            detail.query_count,
            detail.total_passages_returned,
            db_mb
        ),
    };

    Ok((gate, detail))
}

fn pick<'a, T>(rng: &mut DeterministicRng, items: &'a [T], fallback: &'a T) -> &'a T {
    if items.is_empty() {
        fallback
    } else {
        &items[rng.next_usize(items.len())]
    }
}

fn render_markdown_doc(
    rng: &mut DeterministicRng,
    idx: usize,
    primary: &KnowledgeDomain,
    secondary: &KnowledgeDomain,
) -> String {
    let env = *pick(rng, ENVIRONMENTS, &"linux-x86_64");
    let severity = *pick(rng, SEVERITIES, &"medium");
    let p50_us = rng.next_range(120, 4_800);
    let p95_us = p50_us + rng.next_range(250, 9_500);
    let batch_size = rng.next_range(32, 512);
    let extra_notes = rng.next_range(2, 5);
    let kw_list = primary.keywords.join(", ");

    let mut out = String::with_capacity(2_048);
    let _ = writeln!(out, "# {} (Note #{idx:04})", primary.title);
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- Subsystem: `{}` (interacts with `{}`)",
        primary.subsystem, secondary.subsystem
    );
    let _ = writeln!(
        out,
        "- Target host profile: `{env}` | Risk tier: `{severity}`"
    );
    let _ = writeln!(out, "- Key terms: {kw_list}");
    let _ = writeln!(out);
    let _ = writeln!(out, "## Design Summary");
    let _ = writeln!(out);
    let _ = writeln!(out, "{}", primary.summary);
    let _ = writeln!(out, "{}", primary.mechanism);
    let _ = writeln!(out);
    let _ = writeln!(out, "## Cross-Subsystem Integration");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Coordinates `{}` with `{}` so changes in {} never regress {} invariants.",
        primary.rust_type, secondary.rust_type, primary.subsystem, secondary.subsystem
    );
    let _ = writeln!(out, "{}", secondary.summary);
    let _ = writeln!(out);
    let _ = writeln!(out, "## Failure Modes and Mitigation");
    let _ = writeln!(out);
    let _ = writeln!(out, "- Observed failure: {}", primary.failure_mode);
    let _ = writeln!(out, "- Applied mitigation: {}", primary.mitigation);
    let _ = writeln!(out, "- Secondary safeguard: {}", secondary.mitigation);
    let _ = writeln!(out);
    let _ = writeln!(out, "## Measured Checkpoint Table");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Metric | Value | Notes |");
    let _ = writeln!(out, "| --- | ---: | --- |");
    let _ = writeln!(
        out,
        "| Median latency (p50) | {p50_us} us | batch={batch_size} |"
    );
    let _ = writeln!(out, "| Tail latency (p95) | {p95_us} us | host={env} |");
    let _ = writeln!(
        out,
        "| Primary symbol | `{}` | paired with `{}` |",
        primary.rust_type, primary.ts_symbol
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "## Verification Checklist");
    let _ = writeln!(out);

    for step in 1..=extra_notes {
        let kw_a = *pick(rng, primary.keywords, &"sqlite");
        let kw_b = *pick(rng, secondary.keywords, &"telemetry");
        let threshold_ms = rng.next_range(2, 180);
        let _ = writeln!(
            out,
            "{step}. Verify `{kw_a}` behavior alongside `{kw_b}` stays under {threshold_ms} ms on `{env}` (revision {idx:04}.{step})."
        );
    }

    out
}

fn render_rust_doc(
    rng: &mut DeterministicRng,
    idx: usize,
    primary: &KnowledgeDomain,
    secondary: &KnowledgeDomain,
) -> String {
    let capacity = rng.next_range(16, 512);
    let timeout_ms = rng.next_range(50, 5_000);
    let threshold = rng.next_range(4, 64);
    let extra_methods = rng.next_range(2, 4);
    let struct_name = format!("{}{idx:04}", primary.rust_type);

    let mut out = String::with_capacity(2_200);
    let _ = writeln!(out, "//! {} — module instance {idx:04}.", primary.title);
    let _ = writeln!(out, "//! {}", primary.summary);
    let _ = writeln!(out, "//! Mitigation focus: {}", primary.mitigation);
    let _ = writeln!(out);
    let _ = writeln!(out, "use std::collections::BTreeMap;");
    let _ = writeln!(out, "use std::time::Duration;");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "/// Runtime configuration for `{}`.",
        primary.rust_type
    );
    let _ = writeln!(out, "#[derive(Debug, Clone)]");
    let _ = writeln!(out, "pub struct {struct_name} {{");
    let _ = writeln!(out, "    pub subsystem: &'static str,");
    let _ = writeln!(out, "    pub max_batch: usize,");
    let _ = writeln!(out, "    pub deadline: Duration,");
    let _ = writeln!(out, "    pub counters: BTreeMap<String, u64>,");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(out, "impl {struct_name} {{");
    let _ = writeln!(
        out,
        "    /// Creates a bounded coordinator for `{}`.",
        primary.subsystem
    );
    let _ = writeln!(out, "    #[must_use]");
    let _ = writeln!(out, "    pub fn new() -> Self {{");
    let _ = writeln!(out, "        Self {{");
    let _ = writeln!(out, "            subsystem: \"{}\",", primary.subsystem);
    let _ = writeln!(out, "            max_batch: {capacity},");
    let _ = writeln!(
        out,
        "            deadline: Duration::from_millis({timeout_ms}),"
    );
    let _ = writeln!(out, "            counters: BTreeMap::new(),");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "    /// Executes `{}` step while preserving `{}` guarantees.",
        primary.slug, secondary.slug
    );
    let _ = writeln!(
        out,
        "    pub fn apply_step(&mut self, key: &str, items: usize) -> Result<usize, &'static str> {{"
    );
    let _ = writeln!(out, "        // {}", primary.mechanism);
    let _ = writeln!(out, "        if items == 0 {{");
    let _ = writeln!(out, "            return Ok(0);");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "        let accepted = items.min(self.max_batch);");
    let _ = writeln!(
        out,
        "        *self.counters.entry(key.to_owned()).or_insert(0) += accepted as u64;"
    );
    let _ = writeln!(out, "        if accepted > {threshold} {{");
    let _ = writeln!(
        out,
        "            // Guard against: {}",
        primary.failure_mode
    );
    let _ = writeln!(out, "            return Ok(accepted);");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "        Ok(accepted)");
    let _ = writeln!(out, "    }}");

    for m in 0..extra_methods {
        let kw = *pick(rng, primary.keywords, &"sqlite");
        let kw2 = *pick(rng, secondary.keywords, &"telemetry");
        let limit = rng.next_range(8, 256);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "    /// Helper {m} auditing `{kw}` and `{kw2}` boundaries for `{}`.",
            primary.rust_type
        );
        let _ = writeln!(out, "    #[must_use]");
        let _ = writeln!(
            out,
            "    pub fn check_budget_{m}(&self, observed: usize) -> bool {{"
        );
        let _ = writeln!(out, "        observed <= self.max_batch.min({limit})");
        let _ = writeln!(out, "    }}");
    }

    let _ = writeln!(out, "}}");
    out
}

fn render_typescript_doc(
    rng: &mut DeterministicRng,
    idx: usize,
    primary: &KnowledgeDomain,
    secondary: &KnowledgeDomain,
) -> String {
    let window_ms = rng.next_range(4, 60);
    let overscan = rng.next_range(4, 24);
    let max_entries = rng.next_range(64, 2_048);
    let extra_cases = rng.next_range(2, 4);
    let fn_name = format!("{}_{idx:04}", primary.ts_symbol);

    let mut out = String::with_capacity(2_000);
    let _ = writeln!(out, "/**");
    let _ = writeln!(out, " * {} — client module #{idx:04}.", primary.title);
    let _ = writeln!(out, " * {}", primary.summary);
    let _ = writeln!(out, " * Failure protection: {}", primary.mitigation);
    let _ = writeln!(out, " */");
    let _ = writeln!(out);
    let _ = writeln!(out, "export interface TelemetrySnapshot_{idx:04} {{");
    let _ = writeln!(out, "  readonly subsystem: string;");
    let _ = writeln!(out, "  readonly windowMs: number;");
    let _ = writeln!(out, "  readonly overscanRows: number;");
    let _ = writeln!(out, "  readonly activeItems: number;");
    let _ = writeln!(out, "  readonly tags: readonly string[];");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "export const DEFAULT_KEYWORDS_{idx:04}: readonly string[] = ["
    );
    for kw in primary.keywords {
        let _ = writeln!(out, "  \"{kw}\",");
    }
    let _ = writeln!(out, "];");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "export function {fn_name}(activeItems: number): TelemetrySnapshot_{idx:04} {{"
    );
    let _ = writeln!(out, "  // {}", primary.mechanism);
    let _ = writeln!(out, "  // Paired backend type: {}", primary.rust_type);
    let _ = writeln!(out, "  // Secondary contract: {}", secondary.summary);
    let _ = writeln!(
        out,
        "  const bounded = Math.max(0, Math.min(activeItems, {max_entries}));"
    );
    let _ = writeln!(out, "  const tags: string[] = [");
    let _ = writeln!(out, "    \"{}\",", primary.subsystem);
    let _ = writeln!(out, "    \"{}\",", secondary.subsystem);
    let _ = writeln!(out, "    \"{}\",", primary.ts_symbol);
    let _ = writeln!(out, "    \"{}\",", secondary.ts_symbol);
    let _ = writeln!(out, "  ];");

    for c in 0..extra_cases {
        let kw = *pick(rng, primary.keywords, &"virtualized");
        let kw2 = *pick(rng, secondary.keywords, &"citationRange");
        let _ = writeln!(
            out,
            "  if (bounded > {}) {{ tags.push(\"{kw}:{kw2}:{c}\"); }}",
            (c + 1) * 16
        );
    }

    let _ = writeln!(out, "  return {{");
    let _ = writeln!(out, "    subsystem: \"{}\",", primary.subsystem);
    let _ = writeln!(out, "    windowMs: {window_ms},");
    let _ = writeln!(out, "    overscanRows: {overscan},");
    let _ = writeln!(out, "    activeItems: bounded,");
    let _ = writeln!(out, "    tags,");
    let _ = writeln!(out, "  }};");
    let _ = writeln!(out, "}}");
    out
}

fn render_plaintext_doc(
    rng: &mut DeterministicRng,
    idx: usize,
    primary: &KnowledgeDomain,
    secondary: &KnowledgeDomain,
) -> String {
    let env = *pick(rng, ENVIRONMENTS, &"ci-headless-vm");
    let severity = *pick(rng, SEVERITIES, &"medium");
    let notes_count = rng.next_range(3, 6);
    let sample_ms = rng.next_range(5, 190);
    let kw_line = primary.keywords.join(" | ");

    let mut out = String::with_capacity(1_800);
    let _ = writeln!(out, "ENGINEERING NOTE #{idx:04}: {}", primary.title);
    let _ = writeln!(
        out,
        "SUBSYSTEM: {} / {}",
        primary.subsystem, secondary.subsystem
    );
    let _ = writeln!(out, "HOST: {env}   SEVERITY: {severity}");
    let _ = writeln!(out, "KEYWORDS: {kw_line}");
    let _ = writeln!(out);
    let _ = writeln!(out, "CONTEXT:");
    let _ = writeln!(out, "{}", primary.summary);
    let _ = writeln!(out, "{}", primary.mechanism);
    let _ = writeln!(out);
    let _ = writeln!(out, "INCIDENT AND FAILURE ANALYSIS:");
    let _ = writeln!(out, "Risk: {}", primary.failure_mode);
    let _ = writeln!(out, "Fix: {}", primary.mitigation);
    let _ = writeln!(
        out,
        "Related symbols: {} ({}), {} ({})",
        primary.rust_type, primary.ts_symbol, secondary.rust_type, secondary.ts_symbol
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "FOLLOW-UP OBSERVATIONS:");
    let _ = writeln!(
        out,
        "- Baseline latency measurement recorded at {sample_ms} ms on {env}."
    );

    for n in 1..=notes_count {
        let kw_a = *pick(rng, primary.keywords, &"sqlite");
        let kw_b = *pick(rng, secondary.keywords, &"offline");
        let delta_pct = rng.next_range(3, 45);
        let _ = writeln!(
            out,
            "- Observation {n}: tuning {kw_a} with {kw_b} reduced variance by {delta_pct}% across repeated offline runs."
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "SECONDARY CONTEXT:");
    let _ = writeln!(out, "{}", secondary.summary);
    let _ = writeln!(out, "{}", secondary.mitigation);
    out
}

/// Default chunk-count tiers for the RAG vector scaling benchmark (10k and 50k chunks).
pub const DEFAULT_SCALING_CHUNK_TIERS: [usize; 2] = [10_000, 50_000];

/// Alphabetically last document written in scaling corpora so its chunk `seq`
/// always sits past `target_chunks` (and past the legacy 12,000 SQL scan cap).
const SCALING_TAIL_NEEDLE_FILENAME: &str = "zzz_scaling_tail_needle.md";

/// Pure-vector (deliberately misspelled, zero-FTS5) queries used to benchmark
/// Stage 2 contiguous vector scanning end-to-end across all indexed chunks.
const SCALING_PURE_VECTOR_QUERIES: [&str; 10] = [
    "hyperbolc quasr gyroscop obsidin chronometr",
    "reciprocl rank fusin cosin similarty quantizd",
    "sqlit checkpont busy_timout pragma mmap_siz",
    "conversaton dag switch_siblng preferrd leaf",
    "virtualizd timelin overscanRws frame pacng",
    "streamng coalescr flush_intervl tokn_delta",
    "keychan vault zeroiz credentl redactLgs",
    "mcp transprt supervisr stderrRng cancelTokn",
    "incremntal content_hsh symlnk traversl prunng",
    "deterministc splitmx benchmrk telemetr offlin",
];

/// Configuration for the high-chunk-count RAG vector scaling benchmark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeScalingBenchConfig {
    pub seed: u64,
    pub target_chunks: usize,
    pub top_k: usize,
}

impl KnowledgeScalingBenchConfig {
    /// Creates a deterministic scaling benchmark targeting at least `target_chunks` indexed chunks.
    #[must_use]
    pub const fn for_chunks(target_chunks: usize) -> Self {
        Self {
            seed: DEFAULT_SEED,
            target_chunks,
            top_k: DEFAULT_KNOWLEDGE_TOP_K,
        }
    }
}

impl Default for KnowledgeScalingBenchConfig {
    fn default() -> Self {
        Self::for_chunks(DEFAULT_SCALING_CHUNK_TIERS[0])
    }
}

/// Measured latency, recall, truncation, and memory telemetry for a high-chunk-count
/// local RAG vector scaling benchmark run (e.g. 10k or 50k indexed chunks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeScalingBenchReport {
    pub target_chunks: usize,
    pub files_indexed: usize,
    pub chunks_indexed: usize,
    pub index_elapsed_ms: f64,
    pub db_bytes: u64,
    pub cold_query_ms: f64,
    pub warm_query_latency_ms: SummaryStats,
    pub pure_vector_query_latency_ms: SummaryStats,
    pub vector_cache_bytes: usize,
    pub vector_cache_max_bytes: usize,
    pub vector_cache_hits: u64,
    pub vector_cache_misses: u64,
    pub rss_before_kb: Option<u64>,
    pub rss_after_cache_kb: Option<u64>,
    pub truncated_queries: usize,
    pub max_scanned_chunks: usize,
    pub eligible_chunks: usize,
    pub tail_chunk_recalled: bool,
}

/// Deterministically generates a multi-section local Markdown corpus sized to
/// produce at least `target_chunks` indexed chunks plus a trailing tail-needle
/// document (`zzz_scaling_tail_needle.md`) placed alphabetically last.
pub fn generate_scaling_knowledge_corpus(
    root_dir: &Path,
    seed: u64,
    target_chunks: usize,
) -> Result<usize> {
    if target_chunks == 0 {
        bail!("scaling knowledge corpus target_chunks must be >= 1");
    }
    fs::create_dir_all(root_dir).with_context(|| {
        format!(
            "failed to create scaling knowledge corpus root {}",
            root_dir.display()
        )
    })?;

    // Keep file count well under MAX_INDEXABLE_FILES (10,000) and each file well
    // under MAX_INDEXABLE_FILE_BYTES (2 MiB) by packing multi-section files.
    let sections_per_file = if target_chunks >= 5_000 {
        50usize
    } else if target_chunks >= 250 {
        25usize
    } else {
        10usize
    };
    let file_count = target_chunks.div_ceil(sections_per_file).max(1);
    let mut rng = DeterministicRng::new(seed ^ KNOWLEDGE_SEED_SALT ^ 0x5343_414C_4533_3030);

    for file_idx in 0..file_count {
        let primary = &DOMAINS[file_idx % DOMAINS.len()];
        let secondary =
            &DOMAINS[(file_idx + 1 + rng.next_usize(DOMAINS.len() - 1)) % DOMAINS.len()];
        let mut out = String::with_capacity(sections_per_file * 1_200);
        for sec in 0..sections_per_file {
            let domain = if sec % 2 == 0 { primary } else { secondary };
            let kw_a = *pick(&mut rng, domain.keywords, &"sqlite");
            let kw_b = *pick(&mut rng, secondary.keywords, &"telemetry");
            let env = *pick(&mut rng, ENVIRONMENTS, &"linux-x86_64");
            let p50_us = rng.next_range(80, 4_500);
            let _ = writeln!(out, "## {} Section {file_idx:04}.{sec:02}", domain.title);
            let _ = writeln!(out, "Subsystem: {} | Host: {env}", domain.subsystem);
            let _ = writeln!(out, "Summary: {}", domain.summary);
            let _ = writeln!(out, "Mechanism: {}", domain.mechanism);
            let _ = writeln!(out, "Failure: {}", domain.failure_mode);
            let _ = writeln!(out, "Mitigation: {}", domain.mitigation);
            let _ = writeln!(
                out,
                "Symbols: {} {} | Terms: {kw_a} {kw_b} | Baseline: {p50_us}us",
                domain.rust_type, domain.ts_symbol
            );
            // Pad section to ~42 lines so line-aware chunking cleanly produces
            // one chunk per section (MIN_CHUNK_LINES=35, TARGET=45, MAX=60).
            for line in 0..34usize {
                let _ = writeln!(
                    out,
                    "- note {file_idx:04}.{sec:02}.{line:02}: {kw_a} {kw_b}"
                );
            }
            out.push('\n');
        }

        let path = root_dir.join(format!("corpus_{file_idx:04}_{}.md", primary.slug));
        fs::write(&path, out.as_bytes())
            .with_context(|| format!("failed writing scaling corpus file {}", path.display()))?;
    }

    // Alphabetically last file so its chunk `seq` sits at the very tail of the index.
    let tail_path = root_dir.join(SCALING_TAIL_NEEDLE_FILENAME);
    fs::write(
        &tail_path,
        "# Deep Tail Scaling Verification\n\n\
         The hyperbolic_quasar_gyroscope stabilizes the obsidian_chronometer beyond legacy scan bounds.\n",
    )
    .with_context(|| format!("failed writing tail needle file {}", tail_path.display()))?;

    Ok(file_count + 1)
}

/// Runs the high-chunk-count local RAG vector scaling benchmark (e.g. 10k or 50k
/// indexed chunks), measuring indexing time, cold vs warm hybrid query latency,
/// pure-vector scan latency, tail-chunk recall, truncation count, and RAM overhead.
pub fn run_knowledge_scaling_bench(
    config: &KnowledgeScalingBenchConfig,
) -> Result<KnowledgeScalingBenchReport> {
    if config.target_chunks == 0 {
        bail!("knowledge scaling target_chunks must be >= 1");
    }
    let top_k = config.top_k.max(1);

    let temp_dir =
        TempDir::new().context("failed to create temporary directory for scaling benchmark")?;
    let corpus_dir = temp_dir.path().join("corpus");
    let db_path = temp_dir.path().join("shale_knowledge_scaling.sqlite");

    generate_scaling_knowledge_corpus(&corpus_dir, config.seed, config.target_chunks)?;

    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new()))
        .context("failed to open temporary SQLite Store for scaling benchmark")?;
    let folder = store
        .add_knowledge_folder("bench-knowledge-scaling", &corpus_dir)
        .context("failed to register scaling knowledge folder")?;

    let index_start = Instant::now();
    let index_stats = store
        .index_knowledge_folder(&folder.id)
        .context("failed to index scaling knowledge corpus")?;
    let index_elapsed_ms = index_start.elapsed().as_secs_f64() * 1_000.0;

    let rss_before_kb = crate::hardware::read_self_rss_kb();

    // Cold query: lazily populates the contiguous in-memory vector slab and
    // verifies that the tail document (alphabetically last, highest `seq`) is recalled.
    let cold_t0 = Instant::now();
    let cold_res = store
        .query_knowledge(None, SCALING_PURE_VECTOR_QUERIES[0], top_k)
        .context("cold scaling tail-needle query failed")?;
    let cold_query_ms = cold_t0.elapsed().as_secs_f64() * 1_000.0;

    let tail_chunk_recalled = cold_res
        .passages
        .iter()
        .any(|p| p.relative_path == SCALING_TAIL_NEEDLE_FILENAME);
    let mut truncated_queries = usize::from(cold_res.vector_scan_truncated);
    let mut max_scanned_chunks = cold_res.scanned_chunks;
    let mut eligible_chunks = cold_res.eligible_chunks;

    let rss_after_cache_kb = crate::hardware::read_self_rss_kb();

    // Warm hybrid queries across the 30 standard Gate 7 developer queries.
    let mut warm_samples_ms = Vec::with_capacity(DEFAULT_KNOWLEDGE_BENCH_QUERIES.len());
    for &query in &DEFAULT_KNOWLEDGE_BENCH_QUERIES {
        let t0 = Instant::now();
        let res = store
            .query_knowledge(None, query, top_k)
            .with_context(|| format!("warm scaling hybrid query failed: '{query}'"))?;
        warm_samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        if res.vector_scan_truncated {
            truncated_queries += 1;
        }
        max_scanned_chunks = max_scanned_chunks.max(res.scanned_chunks);
        eligible_chunks = eligible_chunks.max(res.eligible_chunks);
        std::hint::black_box(res);
    }

    // Warm pure-vector (zero-FTS5 misspelled) queries stressing full Stage 2 scan.
    let mut pure_vec_samples_ms = Vec::with_capacity(SCALING_PURE_VECTOR_QUERIES.len());
    for &query in &SCALING_PURE_VECTOR_QUERIES {
        let t0 = Instant::now();
        let res = store
            .query_knowledge(None, query, top_k)
            .with_context(|| format!("warm scaling pure-vector query failed: '{query}'"))?;
        pure_vec_samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        if res.vector_scan_truncated {
            truncated_queries += 1;
        }
        max_scanned_chunks = max_scanned_chunks.max(res.scanned_chunks);
        eligible_chunks = eligible_chunks.max(res.eligible_chunks);
        std::hint::black_box(res);
    }

    let cache_stats = store.knowledge_vector_cache_stats();
    let db_bytes = fs::metadata(&db_path).map_or(0, |m| m.len())
        + fs::metadata(temp_dir.path().join("shale_knowledge_scaling.sqlite-wal"))
            .map_or(0, |m| m.len());

    drop(store);
    drop(temp_dir);

    Ok(KnowledgeScalingBenchReport {
        target_chunks: config.target_chunks,
        files_indexed: index_stats.files_indexed,
        chunks_indexed: index_stats.chunks_written,
        index_elapsed_ms,
        db_bytes,
        cold_query_ms,
        warm_query_latency_ms: SummaryStats::from_samples(&warm_samples_ms),
        pure_vector_query_latency_ms: SummaryStats::from_samples(&pure_vec_samples_ms),
        vector_cache_bytes: cache_stats.approx_bytes,
        vector_cache_max_bytes: cache_stats.max_bytes,
        vector_cache_hits: cache_stats.hits,
        vector_cache_misses: cache_stats.misses,
        rss_before_kb,
        rss_after_cache_kb,
        truncated_queries,
        max_scanned_chunks,
        eligible_chunks,
        tail_chunk_recalled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knowledge_queries_have_30_distinct_entries() -> Result<()> {
        assert_eq!(DEFAULT_KNOWLEDGE_BENCH_QUERIES.len(), 30);
        let mut unique = std::collections::BTreeSet::new();
        for q in DEFAULT_KNOWLEDGE_BENCH_QUERIES {
            assert!(!q.trim().is_empty());
            assert!(unique.insert(q), "duplicate query found: {q}");
        }
        Ok(())
    }

    #[test]
    fn corpus_generator_is_byte_for_byte_deterministic() -> Result<()> {
        let dir_a = TempDir::new()?;
        let dir_b = TempDir::new()?;

        let sum_a = generate_knowledge_corpus(dir_a.path(), DEFAULT_SEED, 40)?;
        let sum_b = generate_knowledge_corpus(dir_b.path(), DEFAULT_SEED, 40)?;
        assert_eq!(sum_a, sum_b);
        assert_eq!(sum_a.total_docs, 40);
        assert!(sum_a.markdown_docs > 0);
        assert!(sum_a.rust_docs > 0);
        assert!(sum_a.typescript_docs > 0);
        assert!(sum_a.plaintext_docs > 0);

        let files_a = collect_relative_files(dir_a.path(), dir_a.path())?;
        let files_b = collect_relative_files(dir_b.path(), dir_b.path())?;
        assert_eq!(files_a, files_b);
        Ok(())
    }

    #[test]
    fn knowledge_scaling_bench_recalls_tail_chunk_with_warm_cache() -> Result<()> {
        let cfg = KnowledgeScalingBenchConfig::for_chunks(200);
        let report = run_knowledge_scaling_bench(&cfg)?;
        assert!(
            report.chunks_indexed >= 200,
            "expected >= 200 chunks, got {}",
            report.chunks_indexed
        );
        assert!(
            report.tail_chunk_recalled,
            "expected tail chunk to be recalled via Stage 2 vector scan"
        );
        assert_eq!(report.truncated_queries, 0);
        assert_eq!(report.max_scanned_chunks, report.chunks_indexed);
        assert_eq!(report.eligible_chunks, report.chunks_indexed);
        assert!(report.vector_cache_bytes > 0);
        assert!(report.vector_cache_bytes <= report.vector_cache_max_bytes);
        assert!(report.vector_cache_hits >= 30);
        assert_eq!(report.warm_query_latency_ms.count, 30);
        assert_eq!(report.pure_vector_query_latency_ms.count, 10);
        Ok(())
    }

    #[test]
    #[ignore = "heavy 10k/50k scaling benchmark; run explicitly in release via `cargo test -p shale-bench --release -- --ignored --nocapture` or `shale-bench knowledge-scale`"]
    fn knowledge_scaling_bench_10k_and_50k_chunks() -> Result<()> {
        for target_chunks in DEFAULT_SCALING_CHUNK_TIERS {
            let report = run_knowledge_scaling_bench(&KnowledgeScalingBenchConfig::for_chunks(
                target_chunks,
            ))?;
            assert!(report.chunks_indexed >= target_chunks);
            assert!(report.tail_chunk_recalled);
            assert_eq!(report.truncated_queries, 0);
            assert!(report.vector_cache_bytes <= report.vector_cache_max_bytes);
            eprintln!(
                "[knowledge_scale {}k] chunks={} index={:.1}ms cold={:.2}ms warm_p50={:.2}ms warm_p95={:.2}ms pure_vec_p95={:.2}ms cache={:.2}MiB",
                target_chunks / 1_000,
                report.chunks_indexed,
                report.index_elapsed_ms,
                report.cold_query_ms,
                report.warm_query_latency_ms.p50,
                report.warm_query_latency_ms.p95,
                report.pure_vector_query_latency_ms.p95,
                (report.vector_cache_bytes as f64) / (1024.0 * 1024.0),
            );
        }
        Ok(())
    }

    fn collect_relative_files(root: &Path, dir: &Path) -> Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                out.extend(collect_relative_files(root, &path)?);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| anyhow::anyhow!("strip_prefix failed: {e}"))?
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, fs::read(&path)?));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}
