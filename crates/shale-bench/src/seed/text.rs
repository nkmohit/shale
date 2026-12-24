//! Deterministic prompts, answers, code and tables.

use std::fmt::Write as _;

use crate::corpus::{NON_ASCII_SENTENCES, zipf_paragraph};

use super::DeterministicRng;

pub(super) const TOPICS: &[(&str, &str, &str)] = &[
    (
        "SQLite WAL checkpoint pacing",
        "sqlite",
        "wal_autocheckpoint",
    ),
    (
        "Tokio cancellation safety across select branches",
        "tokio",
        "CancellationToken",
    ),
    (
        "GPUI virtualized list variable-height layout",
        "gpui",
        "MessageScroller",
    ),
    (
        "Vulkan swapchain frame pacing and fence latency",
        "vulkan",
        "vkWaitForFences",
    ),
    (
        "Lock-free ring buffer Acquire/Release ordering",
        "atomics",
        "Ordering::AcqRel",
    ),
    (
        "Incremental byte-level SSE UTF-8 chunk framing",
        "sse",
        "text/event-stream",
    ),
    (
        "FTS5 BM25 ranking with porter unicode61 tokenizer",
        "fts5",
        "bm25(messages_fts)",
    ),
    (
        "Zero-copy arena allocation and lifetime variance",
        "lifetimes",
        "PhantomData",
    ),
    (
        "Raft quorum lease read linearizability under partition",
        "consensus",
        "AppendEntries",
    ),
    (
        "JSON-RPC 2.0 stdio subprocess framing and backpressure",
        "jsonrpc",
        "ToolApprovalState",
    ),
    (
        "PostgreSQL B-tree page split amplification on random UUIDs",
        "btree",
        "UUIDv7",
    ),
    (
        "TypeScript discriminated union state reducer exhaustiveness",
        "typescript",
        "assertNever",
    ),
    (
        "Python asyncio TaskGroup structured concurrency cleanup",
        "asyncio",
        "TaskGroup",
    ),
    (
        "SIMD prefix scan vectorization and cache-line alignment",
        "simd",
        "align(64)",
    ),
    (
        "HTTP/2 flow-control window starvation on multiplexed streams",
        "http2",
        "WINDOW_UPDATE",
    ),
    (
        "OS keychain credential isolation and volatile zeroization",
        "security",
        "write_volatile",
    ),
];

const FOLLOWUP_VERBS: &[&str] = &[
    "Diagnose latency tail spikes in",
    "Show a production-ready implementation for",
    "Benchmark memory layout trade-offs in",
    "Compare failure recovery paths for",
    "Optimize cache locality and allocations in",
    "Verify boundary invariants when testing",
    "Refactor streaming backpressure handling in",
    "Analyze p95/p99 contention bottlenecks in",
];

pub(crate) const PROSE_PARAGRAPHS: &[&str] = &[
    "Under sustained concurrent load, tail latency is dominated by queuing delay and cache-line bouncing rather than raw instruction throughput. Keeping hot metadata structures compact and avoiding per-chunk heap allocations ensures the working set stays resident in L1/L2 cache across context switches.",
    "When decoupling background I/O tasks from an immediate-mode GPU UI thread, streaming deltas must be coalesced into fixed 8 ms frame windows. Emitting at most one state mutation per vsync interval eliminates redundant layout passes while preserving sub-frame responsiveness at 120 Hz.",
    "In SQLite WAL mode, readers snapshot a consistent end-mark in the write-ahead log without blocking concurrent single-writer transactions. Pairing `PRAGMA synchronous = NORMAL` with bounded batch transactions and an FTS5 `porter unicode61` index delivers single-digit millisecond full-text search across 100,000+ documents.",
    "Non-destructive conversation branching models every message as an immutable node linked by `parent_id`, storing an explicit `preferred_child` pointer per ancestor. Switching between sibling branches at depth `D` updates ancestor preferences and descends to the preferred leaf in strict `O(D)` time.",
    "Byte-stream framing over TCP must never assume UTF-8 codepoint alignment at packet boundaries. Buffering raw bytes until newline delimiters (`\\n` or `\\r\\n`) before UTF-8 decoding prevents spurious replacement characters when 3- or 4-byte sequences straddle two socket reads.",
    "Subprocess isolation for local tool execution requires clearing inherited environment variables so provider API credentials never leak into child address spaces. Explicit per-invocation user approval gates ensure untrusted tool arguments cannot execute side effects silently.",
];

/// Query rotation of the soak benchmark, exercising single terms, multi-term AND, phrases, and prefixes.
pub const DEFAULT_FTS5_BENCH_QUERIES: &[&str] = &[
    "sqlite",
    "vulkan",
    "tokio",
    "gpui",
    "linearizability",
    "backpressure",
    "fts5",
    "zeroization",
    "quorum",
    "swapchain",
    "sqlite wal checkpoint",
    "tokio cancellation select",
    "gpui virtualized layout",
    "byte-level sse utf-8",
    "lock-free ring buffer",
    "bm25 porter unicode61",
    "json-rpc stdio subprocess",
    "btree uuidv7 page split",
    "http2 flow-control window",
    "keychain volatile zeroization",
    "\"frame windows\"",
    "\"write-ahead log\"",
    "\"sibling branches\"",
    "\"packet boundaries\"",
    "\"working set\"",
    "checkpoint*",
    "lineariz*",
    "coalesc*",
    "allocat*",
    "subproc*",
    "Ordering AcqRel",
    "CancellationToken select",
    "MessageScroller height",
    "vkWaitForFences latency",
    "ToolApprovalState stdio",
    "AppendEntries partition",
    "TaskGroup asyncio",
    "assertNever reducer",
    "PhantomData variance",
    "wal_autocheckpoint readers",
    "cache-line bouncing L2",
    "120 Hz vsync layout",
    "parent_id preferred_child",
    "UTF-8 codepoint socket",
    "environment variables credentials",
    "rust async stream",
    "python pytest fixture",
    "typescript state reducer",
    "sql explain query plan",
    "p95 p99 latency budget",
];

#[derive(Debug, Clone, Copy)]
pub(crate) enum CodeLang {
    Rust,
    Python,
    TypeScript,
    Sql,
}

impl CodeLang {
    pub(crate) const ALL: &[Self] = &[Self::Rust, Self::Python, Self::TypeScript, Self::Sql];

    const fn fence_tag(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Sql => "sql",
        }
    }
}

/// Returns one of the fixed paragraphs, or in 3 of 4 cases one drawn from a vocabulary of 50,000
/// words, so that the lengths of the FTS5 posting lists differ as in a real chat history.
fn prose_paragraph(rng: &mut DeterministicRng) -> String {
    let mut paragraph = if rng.chance_pct(25) {
        (*rng.pick(PROSE_PARAGRAPHS, &PROSE_PARAGRAPHS[0])).to_owned()
    } else {
        zipf_paragraph(rng)
    };
    if rng.chance_pct(3) {
        paragraph.push(' ');
        paragraph.push_str(rng.pick(NON_ASCII_SENTENCES, &NON_ASCII_SENTENCES[0]));
    }
    paragraph
}

pub(super) fn generate_user_prompt(
    rng: &mut DeterministicRng,
    depth: usize,
    compact_mode: bool,
) -> String {
    let fallback_verb = &FOLLOWUP_VERBS[0];
    let verb = *rng.pick(FOLLOWUP_VERBS, fallback_verb);
    let fallback_topic = &TOPICS[0];
    let &(topic, tag, symbol) = rng.pick(TOPICS, fallback_topic);

    // 70% short 1-line prompts; 30% 2-paragraph context-rich prompts.
    if compact_mode || rng.chance_pct(70) {
        format!("{verb} {topic} using `{symbol}` (turn {depth}, module `{tag}`).")
    } else {
        let p = prose_paragraph(rng);
        format!(
            "{verb} {topic} around `{symbol}` (turn {depth}, subsystem `{tag}`).\n\nContext from profiling:\n{p}"
        )
    }
}

pub(super) fn generate_assistant_reply(
    rng: &mut DeterministicRng,
    depth: usize,
    compact_mode: bool,
) -> String {
    let fallback_topic = &TOPICS[0];
    let &(topic, tag, symbol) = rng.pick(TOPICS, fallback_topic);

    if compact_mode {
        let p = prose_paragraph(rng);
        return format!("### {topic} (`{symbol}`)\n\n{p}");
    }

    // Varied heights across 4 realistic shapes:
    // 0: concise 2-paragraph technical explanation
    // 1: multi-paragraph deep dive + 15–80 line fenced code block
    // 2: explanation + Markdown benchmark/schema table (4–5 cols)
    // 3: full deep dive + 15–80 line fenced code block + Markdown table
    let shape = rng.next_usize(4);
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "### {topic} — `{symbol}` (`{tag}`)");
    out.push('\n');

    let para_count = match shape {
        0 => rng.next_range(2, 3),
        1 => rng.next_range(1, 3),
        2 => rng.next_range(2, 4),
        _ => rng.next_range(2, 4),
    };
    for i in 0..para_count {
        out.push_str(&prose_paragraph(rng));
        if i + 1 < para_count {
            out.push_str("\n\n");
        }
    }

    if shape == 1 || shape == 3 {
        out.push_str("\n\n");
        let lang = *rng.pick(CodeLang::ALL, &CodeLang::Rust);
        let target_lines = rng.next_range(15, 80);
        let code = generate_fenced_code_block(lang, target_lines, tag, symbol, depth);
        out.push_str(&code);
    }

    if shape == 2 || shape == 3 {
        out.push_str("\n\n");
        let rows = rng.next_range(4, 8);
        let table = generate_markdown_table(rng, tag, rows);
        out.push_str(&table);
    }

    out
}

/// Generates a syntactically realistic fenced code block in Rust, Python, TypeScript, or SQL
/// whose inner code body contains `target_lines` (`15..=80`) lines.
pub(crate) fn generate_fenced_code_block(
    lang: CodeLang,
    target_lines: usize,
    tag: &str,
    symbol: &str,
    depth: usize,
) -> String {
    let desired = target_lines.clamp(15, 80);
    let mut lines: Vec<String> = Vec::with_capacity(desired);

    match lang {
        CodeLang::Rust => {
            lines.push(format!("// Module: {tag} | invariant anchor: {symbol}"));
            lines.push("use std::collections::VecDeque;".to_owned());
            lines.push("use std::time::{Duration, Instant};".to_owned());
            lines.push(String::new());
            lines.push("#[derive(Debug, Clone)]".to_owned());
            lines.push(format!("pub struct BatchWindow{depth} {{"));
            lines.push("    capacity: usize,".to_owned());
            lines.push("    flush_interval: Duration,".to_owned());
            lines.push("    pending: VecDeque<String>,".to_owned());
            lines.push("    last_flush: Instant,".to_owned());
            lines.push("}".to_owned());
            lines.push(String::new());
            lines.push(format!("impl BatchWindow{depth} {{"));
            lines.push("    pub fn new(capacity: usize, window_ms: u64) -> Self {".to_owned());
            let body_extra = desired.saturating_sub(21);
            for idx in 0..body_extra {
                lines.push(format!(
                    "        let _probe_{idx} = capacity.saturating_add({idx});"
                ));
            }
            lines.push("        Self {".to_owned());
            lines.push("            capacity: capacity.max(1),".to_owned());
            lines.push("            flush_interval: Duration::from_millis(window_ms),".to_owned());
            lines.push("            pending: VecDeque::with_capacity(capacity.max(1)),".to_owned());
            lines.push("            last_flush: Instant::now(),".to_owned());
            lines.push("        }".to_owned());
            lines.push("    }".to_owned());
            lines.push("}".to_owned());
        }
        CodeLang::Python => {
            lines.push(format!("# Subsystem: {tag} | symbol: {symbol}"));
            lines.push("from dataclasses import dataclass, field".to_owned());
            lines.push("import asyncio".to_owned());
            lines.push("import time".to_owned());
            lines.push(String::new());
            lines.push("@dataclass(slots=True)".to_owned());
            lines.push(format!("class StreamCoalescer{depth}:"));
            lines.push("    window_sec: float = 0.008".to_owned());
            lines.push("    chunks: list[str] = field(default_factory=list)".to_owned());
            lines.push("    flushed_batches: int = 0".to_owned());
            lines.push(String::new());
            lines.push("    async def ingest(self, token: str) -> str | None:".to_owned());
            lines.push("        self.chunks.append(token)".to_owned());
            let body_extra = desired.saturating_sub(17);
            for idx in 0..body_extra {
                lines.push(format!(
                    "        step_metric_{idx} = len(self.chunks) + {idx}"
                ));
            }
            lines.push("        if len(self.chunks) >= 16:".to_owned());
            lines.push("            batch = ''.join(self.chunks)".to_owned());
            lines.push("            self.chunks.clear()".to_owned());
            lines.push("            return batch".to_owned());
        }
        CodeLang::TypeScript => {
            lines.push(format!("// Subsystem: {tag} | symbol: {symbol}"));
            lines.push(format!("export interface TelemetrySample{depth} {{"));
            lines.push("  readonly columnIndex: number;".to_owned());
            lines.push("  readonly ttftMs: number;".to_owned());
            lines.push("  readonly tokensPerSec: number;".to_owned());
            lines.push("  readonly active: boolean;".to_owned());
            lines.push("}".to_owned());
            lines.push(String::new());
            lines.push(format!(
                "export function aggregateArenaMetrics{depth}(samples: readonly TelemetrySample{depth}[]): number {{"
            ));
            lines.push("  let totalThroughput = 0;".to_owned());
            let body_extra = desired.saturating_sub(15);
            for idx in 0..body_extra {
                lines.push(format!(
                    "  const weight_{idx} = samples.length > {idx} ? 1 : 0;"
                ));
            }
            lines.push("  for (const item of samples) {".to_owned());
            lines.push("    if (item.active) totalThroughput += item.tokensPerSec;".to_owned());
            lines.push("  }".to_owned());
            lines.push("  return totalThroughput;".to_owned());
            lines.push("}".to_owned());
        }
        CodeLang::Sql => {
            lines.push(format!("-- Subsystem: {tag} | symbol: {symbol}"));
            lines.push("PRAGMA journal_mode = WAL;".to_owned());
            lines.push("PRAGMA synchronous = NORMAL;".to_owned());
            lines.push("WITH ranked_matches AS (".to_owned());
            lines.push("    SELECT".to_owned());
            lines.push("        f.conversation_id,".to_owned());
            lines.push("        f.message_id,".to_owned());
            lines.push("        bm25(messages_fts) AS rank_score,".to_owned());
            let body_extra = desired.saturating_sub(15);
            for idx in 0..body_extra {
                lines.push(format!("        ({idx} + 1) AS bucket_stage_{idx},"));
            }
            lines.push("        snippet(messages_fts, 0, '[', ']', '…', 16) AS excerpt".to_owned());
            lines.push("    FROM messages_fts AS f".to_owned());
            lines.push(format!("    WHERE messages_fts MATCH '{tag}'"));
            lines.push(")".to_owned());
            lines.push("SELECT conversation_id, message_id, excerpt".to_owned());
            lines.push("FROM ranked_matches".to_owned());
            lines.push("ORDER BY rank_score ASC LIMIT 50;".to_owned());
        }
    }

    lines.truncate(desired);
    while lines.len() < desired {
        lines.push(String::new());
    }

    let mut block = String::with_capacity(desired * 48);
    let _ = writeln!(block, "```{}", lang.fence_tag());
    for line in &lines {
        let _ = writeln!(block, "{line}");
    }
    block.push_str("```");
    block
}

fn generate_markdown_table(rng: &mut DeterministicRng, tag: &str, rows: usize) -> String {
    let mut table = String::with_capacity(384);
    table.push_str("| Stage | Subsystem | p50 (ms) | p95 (ms) | Allocation (KiB) |\n");
    table.push_str("| --- | --- | ---: | ---: | ---: |\n");
    for idx in 0..rows {
        let p50 = (rng.next_range(12, 480) as f64) / 100.0;
        let p95 = p50 * 1.45 + 0.12;
        let alloc_kb = rng.next_range(4, 256);
        let _ = writeln!(
            table,
            "| stage_{idx} | `{tag}` | {p50:.2} | {p95:.2} | {alloc_kb} |"
        );
    }
    if table.ends_with('\n') {
        table.pop();
    }
    table
}

pub(super) fn truncate_chars(input: &str, max_chars: usize) -> String {
    let first_line = input.lines().next().unwrap_or("");
    let mut chars = first_line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
