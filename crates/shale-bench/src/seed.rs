//! Deterministic PRNG seed corpus generator and multi-format exporters.
//!
//! Produces byte-for-byte reproducible developer conversations across machines
//! (1k, 10k, 100k, or custom counts) with variable message heights:
//! - 1-line developer prompts
//! - multi-paragraph systems & architecture explanations
//! - 15–80 line fenced Rust, Python, TypeScript, and SQL code blocks
//! - 4–5 column Markdown benchmark and schema tables
//! - non-destructive sibling branches (edited prompts and regenerated replies)
//!
//! Exports identical seeded datasets to:
//! 1. Shale SQLite WAL + FTS5 database (`messages_fts` with `porter unicode61`)
//! 2. Portable Shale JSON corpus (`seed_1k.json`, `seed_10k.json`, `seed_100k.json`)
//! 3. ChatGPT-compatible `conversations.json` archive for cross-app import into
//!    Shale, Cherry Studio, and Chatbox.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use shale_core::{
    Conversation, ConversationId, ConversationSummary, ConversationTree, Folder, FolderId, Message,
    MessageId, MessageStatus, ProviderKind, ResponseLatency, Role, SearchHit, TokenUsage,
};
use uuid::Uuid;

/// Default 64-bit deterministic seed (`"SHALE_B1"` in ASCII hex).
pub const DEFAULT_SEED: u64 = 0x5348_414C_455F_4231;

/// Fixed reference epoch (`2026-01-15T09:00:00Z`) so generated timestamps never depend on wall clock.
const BASE_EPOCH_SECS: i64 = 1_768_467_600;

/// Platform-independent `SplitMix64` deterministic pseudo-random generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Initializes the generator from a 64-bit seed.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            state: seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// Advances the state and returns the next 64-bit value.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniformly maps the next value into `0..upper_exclusive` (returns `0` if `upper_exclusive <= 1`).
    pub fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            return 0;
        }
        (self.next_u64() % (upper_exclusive as u64)) as usize
    }

    /// Uniformly samples an inclusive integer in `low..=high`.
    pub fn next_range(&mut self, low: usize, high: usize) -> usize {
        if high <= low {
            return low;
        }
        low + self.next_usize(high - low + 1)
    }

    /// Returns `true` with probability `percent / 100`.
    pub fn chance_pct(&mut self, percent: usize) -> bool {
        if percent == 0 {
            return false;
        }
        if percent >= 100 {
            return true;
        }
        self.next_usize(100) < percent
    }

    /// Deterministically synthesizes an RFC 4122 v4-shaped [`Uuid`] without external entropy.
    pub fn next_uuid(&mut self) -> Uuid {
        let hi = self.next_u64();
        let lo = self.next_u64();
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&hi.to_be_bytes());
        bytes[8..].copy_from_slice(&lo.to_be_bytes());
        // Set RFC 4122 version 4 and variant 1 bits.
        bytes[6] = (bytes[6] & 0x0F) | 0x40;
        bytes[8] = (bytes[8] & 0x3F) | 0x80;
        Uuid::from_bytes(bytes)
    }

    fn pick<'a, T>(&mut self, items: &'a [T], fallback: &'a T) -> &'a T {
        if items.is_empty() {
            fallback
        } else {
            &items[self.next_usize(items.len())]
        }
    }
}

/// Named corpus size presets (`1k`, `10k`, `100k`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeedPreset {
    OneK,
    TenK,
    HundredK,
}

impl SeedPreset {
    /// Parses `"1k"`, `"10k"`, or `"100k"`.
    pub fn parse(label: &str) -> Result<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "1k" | "1000" => Ok(Self::OneK),
            "10k" | "10000" => Ok(Self::TenK),
            "100k" | "100000" => Ok(Self::HundredK),
            other => bail!("unknown seed preset '{other}' (expected 1k, 10k, or 100k)"),
        }
    }

    /// Canonical filename stem (`seed_1k`, `seed_10k`, `seed_100k`).
    #[must_use]
    pub const fn file_stem(&self) -> &'static str {
        match self {
            Self::OneK => "seed_1k",
            Self::TenK => "seed_10k",
            Self::HundredK => "seed_100k",
        }
    }

    /// Total messages in this preset.
    #[must_use]
    pub const fn total_messages(&self) -> usize {
        match self {
            Self::OneK => 1_000,
            Self::TenK => 10_000,
            Self::HundredK => 100_000,
        }
    }

    /// Default messages per conversation (`50`).
    #[must_use]
    pub const fn messages_per_conversation(&self) -> usize {
        50
    }
}

/// Configuration for generating a deterministic multi-conversation dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeedConfig {
    pub seed: u64,
    pub total_messages: usize,
    pub messages_per_conversation: usize,
    /// Percentage (`0..=100`) of conversations that include non-destructive sibling branches.
    pub branch_conversation_pct: usize,
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self::from_preset(SeedPreset::TenK, DEFAULT_SEED)
    }
}

impl SeedConfig {
    /// Builds a [`SeedConfig`] for one of the standard presets (`1k`, `10k`, `100k`).
    #[must_use]
    pub const fn from_preset(preset: SeedPreset, seed: u64) -> Self {
        Self {
            seed,
            total_messages: preset.total_messages(),
            messages_per_conversation: preset.messages_per_conversation(),
            branch_conversation_pct: 30,
        }
    }

    /// Builds a custom [`SeedConfig`] with `total_messages` distributed across conversations of size `per_chat`.
    #[must_use]
    pub fn custom(seed: u64, total_messages: usize, per_chat: usize) -> Self {
        Self {
            seed,
            total_messages: total_messages.max(1),
            messages_per_conversation: per_chat.max(2),
            branch_conversation_pct: 30,
        }
    }
}

/// One generated conversation header together with all of its tree messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeededConversation {
    pub conversation: Conversation,
    pub messages: Vec<Message>,
}

impl SeededConversation {
    /// Converts this seeded conversation into a validated [`ConversationTree`].
    pub fn into_tree(self) -> Result<ConversationTree> {
        ConversationTree::from_messages(self.conversation, self.messages)
            .context("failed to construct ConversationTree from seeded messages")
    }

    /// Builds a lightweight sidebar [`ConversationSummary`].
    #[must_use]
    pub fn summary(&self) -> ConversationSummary {
        let preview = self
            .messages
            .first()
            .map(|m| truncate_chars(&m.content, 80));
        ConversationSummary {
            id: self.conversation.id,
            title: self.conversation.title.clone(),
            folder_id: self.conversation.folder_id,
            pinned: self.conversation.pinned,
            preset_id: self.conversation.preset_id,
            created_at: self.conversation.created_at,
            updated_at: self.conversation.updated_at,
            message_count: self.messages.len(),
            preview,
        }
    }
}

/// Complete portable JSON corpus document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortableSeedCorpus {
    pub generator: String,
    pub schema_version: u32,
    pub seed: u64,
    pub total_conversations: usize,
    pub total_messages: usize,
    pub folders: Vec<Folder>,
    pub conversations: Vec<SeededConversation>,
}

/// Single-tree fixture used by Gate 1 (`ConversationTree` 10k load & depth-1000 sibling switch).
#[derive(Debug, Clone)]
pub struct BranchingTreeFixture {
    pub conversation: Conversation,
    pub messages: Vec<Message>,
    /// Primary message node located at `pivot_depth` (0-indexed from root).
    pub pivot_primary_id: MessageId,
    /// Alternate sibling node sharing the same parent as `pivot_primary_id` at `pivot_depth`.
    pub pivot_alt_sibling_id: MessageId,
    /// Actual 0-based depth of `pivot_primary_id` and `pivot_alt_sibling_id`.
    pub pivot_depth: usize,
}

const FOLDER_NAMES: &[&str] = &[
    "Systems & Rust",
    "Database & SQLite",
    "Frontend & TypeScript",
    "Distributed & Inference",
];

const MODEL_ROTATION: &[(ProviderKind, &str)] = &[
    (ProviderKind::Anthropic, "claude-sonnet-4-20250514"),
    (ProviderKind::OpenAi, "gpt-4.1"),
    (ProviderKind::Google, "gemini-2.5-pro"),
    (ProviderKind::Ollama, "qwen2.5-coder:14b"),
    (ProviderKind::OpenAi, "o4-mini"),
    (ProviderKind::Google, "gemini-2.5-flash"),
];

const TOPICS: &[(&str, &str, &str)] = &[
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

const PROSE_PARAGRAPHS: &[&str] = &[
    "Under sustained concurrent load, tail latency is dominated by queuing delay and cache-line bouncing rather than raw instruction throughput. Keeping hot metadata structures compact and avoiding per-chunk heap allocations ensures the working set stays resident in L1/L2 cache across context switches.",
    "When decoupling background I/O tasks from an immediate-mode GPU UI thread, streaming deltas must be coalesced into fixed 8 ms frame windows. Emitting at most one state mutation per vsync interval eliminates redundant layout passes while preserving sub-frame responsiveness at 120 Hz.",
    "In SQLite WAL mode, readers snapshot a consistent end-mark in the write-ahead log without blocking concurrent single-writer transactions. Pairing `PRAGMA synchronous = NORMAL` with bounded batch transactions and an FTS5 `porter unicode61` index delivers single-digit millisecond full-text search across 100,000+ documents.",
    "Non-destructive conversation branching models every message as an immutable node linked by `parent_id`, storing an explicit `preferred_child` pointer per ancestor. Switching between sibling branches at depth `D` updates ancestor preferences and descends to the preferred leaf in strict `O(D)` time.",
    "Byte-stream framing over TCP must never assume UTF-8 codepoint alignment at packet boundaries. Buffering raw bytes until newline delimiters (`\\n` or `\\r\\n`) before UTF-8 decoding prevents spurious replacement characters when 3- or 4-byte sequences straddle two socket reads.",
    "Subprocess isolation for local tool execution requires clearing inherited environment variables so provider API credentials never leak into child address spaces. Explicit per-invocation user approval gates ensure untrusted tool arguments cannot execute side effects silently.",
];

/// Diverse 50-query benchmark workload exercising single terms, multi-term AND, phrases, and prefixes.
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
enum CodeLang {
    Rust,
    Python,
    TypeScript,
    Sql,
}

impl CodeLang {
    const ALL: &[Self] = &[Self::Rust, Self::Python, Self::TypeScript, Self::Sql];

    const fn fence_tag(&self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::Sql => "sql",
        }
    }
}

/// Deterministically generates folders for a corpus seed.
#[must_use]
pub fn generate_folders(seed: u64) -> Vec<Folder> {
    let mut rng = DeterministicRng::new(seed ^ 0xF01D_E200);
    FOLDER_NAMES
        .iter()
        .enumerate()
        .map(|(idx, &name)| Folder {
            id: FolderId::from_uuid(rng.next_uuid()),
            name: name.to_owned(),
            sort_order: idx as i32,
        })
        .collect()
}

/// Streams deterministically generated conversations one at a time without holding
/// the entire corpus in memory simultaneously.
pub fn for_each_seeded_conversation<F>(
    config: SeedConfig,
    mut on_conv: F,
) -> Result<(Vec<Folder>, usize)>
where
    F: FnMut(SeededConversation) -> Result<()>,
{
    let folders = generate_folders(config.seed);
    let mut rng = DeterministicRng::new(config.seed);
    let mut remaining = config.total_messages;
    let mut conv_index = 0usize;

    while remaining > 0 {
        let target_len = remaining.min(config.messages_per_conversation.max(1));
        let has_branches = target_len >= 8 && rng.chance_pct(config.branch_conversation_pct);
        let seeded =
            build_one_conversation(&mut rng, conv_index, target_len, has_branches, &folders);
        remaining = remaining.saturating_sub(seeded.messages.len());
        on_conv(seeded)?;
        conv_index += 1;
    }

    Ok((folders, conv_index))
}

/// Generates a full [`PortableSeedCorpus`] in memory.
pub fn generate_corpus(config: SeedConfig) -> Result<PortableSeedCorpus> {
    let estimated_convs = config
        .total_messages
        .div_ceil(config.messages_per_conversation.max(1));
    let mut conversations = Vec::with_capacity(estimated_convs);
    let mut actual_messages = 0usize;

    let (folders, _) = for_each_seeded_conversation(config, |conv| {
        actual_messages += conv.messages.len();
        conversations.push(conv);
        Ok(())
    })?;

    Ok(PortableSeedCorpus {
        generator: "shale-bench".to_owned(),
        schema_version: 1,
        seed: config.seed,
        total_conversations: conversations.len(),
        total_messages: actual_messages,
        folders,
        conversations,
    })
}

/// Builds a single branching conversation tree with `total_messages` nodes and a
/// guaranteed sibling fork at `required_pivot_depth` (clamped when `total_messages` is small).
///
/// Designed for Gate 1 (`ConversationTree` 10,000-node load + `switch_sibling` at depth 1,000).
pub fn generate_single_branching_tree(
    seed: u64,
    total_messages: usize,
    required_pivot_depth: usize,
) -> Result<BranchingTreeFixture> {
    let count = total_messages.max(4);
    // Ensure main trunk reaches past `required_pivot_depth` while keeping realistic branch fan-out.
    let pivot_depth = required_pivot_depth.min(count.saturating_sub(3)).max(1);
    let trunk_len = (pivot_depth + 200)
        .min(count.saturating_sub(1))
        .max(pivot_depth + 1);

    let mut rng = DeterministicRng::new(seed ^ 0x72EE_10AD);
    let conv_id = ConversationId::from_uuid(rng.next_uuid());
    let mut tick_us: i64 = 0;
    let created_at = timestamp_from_offset_us(tick_us);

    let mut messages: Vec<Message> = Vec::with_capacity(count);
    let mut trunk_ids: Vec<MessageId> = Vec::with_capacity(trunk_len);

    // 1. Construct main trunk (`0..trunk_len`).
    let mut parent: Option<MessageId> = None;
    for depth in 0..trunk_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(&mut rng, conv_id, parent, depth, ts, true);
        let id = msg.id;
        trunk_ids.push(id);
        messages.push(msg);
        parent = Some(id);
    }

    let pivot_primary_id = trunk_ids[pivot_depth];
    let pivot_parent_id = trunk_ids.get(pivot_depth.wrapping_sub(1)).copied();

    // 2. Construct guaranteed sibling branch at `pivot_depth` with its own descendant chain.
    let pivot_branch_budget = count.saturating_sub(messages.len());
    let pivot_chain_len = pivot_branch_budget.clamp(1, 32);
    let mut pivot_alt_sibling_id = pivot_primary_id;
    let mut branch_parent = pivot_parent_id;

    for step in 0..pivot_chain_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(
            &mut rng,
            conv_id,
            branch_parent,
            pivot_depth + step,
            ts,
            true,
        );
        if step == 0 {
            pivot_alt_sibling_id = msg.id;
        }
        branch_parent = Some(msg.id);
        messages.push(msg);
    }

    // 3. Distribute remaining nodes across realistic side branches along the trunk.
    let mut anchor_cursor = 12usize;
    while messages.len() < count {
        let anchor_depth = anchor_cursor % trunk_len;
        anchor_cursor = anchor_cursor.wrapping_add(19);
        let anchor_parent = if anchor_depth == 0 {
            None
        } else {
            Some(trunk_ids[anchor_depth - 1])
        };
        let remaining = count - messages.len();
        let side_len = rng.next_range(4, 28).min(remaining);
        let mut side_parent = anchor_parent;
        for step in 0..side_len {
            tick_us += 1_000_000;
            let ts = timestamp_from_offset_us(tick_us);
            // Keep side-branch payloads concise after rich samples so 10k fixture builds instantaneously.
            let compact = messages.len() > 2_000 && !rng.chance_pct(15);
            let msg = make_message(
                &mut rng,
                conv_id,
                side_parent,
                anchor_depth + step,
                ts,
                compact,
            );
            side_parent = Some(msg.id);
            messages.push(msg);
        }
    }

    let active_leaf = trunk_ids.last().copied();
    let updated_at = timestamp_from_offset_us(tick_us);
    let conversation = Conversation {
        id: conv_id,
        title: format!("Branching Architecture Session ({count} msgs)"),
        folder_id: None,
        pinned: true,
        preset_id: None,
        created_at,
        updated_at,
        active_leaf,
    };

    Ok(BranchingTreeFixture {
        conversation,
        messages,
        pivot_primary_id,
        pivot_alt_sibling_id,
        pivot_depth,
    })
}

fn build_one_conversation(
    rng: &mut DeterministicRng,
    conv_index: usize,
    target_len: usize,
    has_branches: bool,
    folders: &[Folder],
) -> SeededConversation {
    let conv_id = ConversationId::from_uuid(rng.next_uuid());
    let base_us = (conv_index as i64) * 600_000_000;
    let mut tick_us = base_us;
    let created_at = timestamp_from_offset_us(tick_us);

    let fallback_topic = &TOPICS[0];
    let &(topic_title, tag, symbol) = rng.pick(TOPICS, fallback_topic);
    let title = format!("{topic_title} #{conv_index:04} [{tag}/{symbol}]");
    let folder_id = if !folders.is_empty() && rng.chance_pct(75) {
        Some(folders[conv_index % folders.len()].id)
    } else {
        None
    };
    let pinned = conv_index < 6;

    let mut messages = Vec::with_capacity(target_len);
    let trunk_len = if has_branches {
        ((target_len * 3) / 4).max(4)
    } else {
        target_len
    };

    let mut trunk_ids = Vec::with_capacity(trunk_len);
    let mut parent: Option<MessageId> = None;

    for turn_idx in 0..trunk_len {
        tick_us += 1_000_000;
        let ts = timestamp_from_offset_us(tick_us);
        let msg = make_message(rng, conv_id, parent, turn_idx, ts, false);
        trunk_ids.push(msg.id);
        parent = Some(msg.id);
        messages.push(msg);
    }

    let active_leaf = trunk_ids.last().copied();

    // Add realistic sibling branches (edited user prompt + regenerated assistant response)
    // until `messages.len() == target_len`.
    while messages.len() < target_len {
        let branch_depth = rng.next_range(1, trunk_ids.len().saturating_sub(1).max(1));
        let branch_parent = if branch_depth == 0 {
            None
        } else {
            trunk_ids.get(branch_depth - 1).copied()
        };
        let remaining = target_len - messages.len();
        let branch_len = rng.next_range(2, 6).min(remaining);
        let mut cur_parent = branch_parent;
        for step in 0..branch_len {
            tick_us += 1_000_000;
            let ts = timestamp_from_offset_us(tick_us);
            let msg = make_message(rng, conv_id, cur_parent, branch_depth + step, ts, false);
            cur_parent = Some(msg.id);
            messages.push(msg);
        }
    }

    let updated_at = timestamp_from_offset_us(tick_us);
    let conversation = Conversation {
        id: conv_id,
        title,
        folder_id,
        pinned,
        preset_id: None,
        created_at,
        updated_at,
        active_leaf,
    };

    SeededConversation {
        conversation,
        messages,
    }
}

fn make_message(
    rng: &mut DeterministicRng,
    conversation_id: ConversationId,
    parent_id: Option<MessageId>,
    depth: usize,
    created_at: DateTime<Utc>,
    compact_mode: bool,
) -> Message {
    let id = MessageId::from_uuid(rng.next_uuid());
    let is_user = depth.is_multiple_of(2);

    if is_user {
        let content = generate_user_prompt(rng, depth, compact_mode);
        Message {
            id,
            conversation_id,
            parent_id,
            role: Role::User,
            content,
            reasoning: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at,
            status: MessageStatus::Complete,
        }
    } else {
        let fallback_model = &MODEL_ROTATION[0];
        let &(provider, model_id) = rng.pick(MODEL_ROTATION, fallback_model);
        let content = generate_assistant_reply(rng, depth, compact_mode);
        let reasoning = if !compact_mode && rng.chance_pct(25) {
            Some(format!(
                "Evaluating invariants at depth {depth}: checking memory alignment, tail latency p99 bounds, and cancellation safety."
            ))
        } else {
            None
        };
        let input_tokens = 120 + (rng.next_range(20, 600) as u64);
        let output_tokens = ((content.len() / 4).max(24)) as u64;
        let reasoning_tokens = reasoning.as_ref().map_or(0, |r| (r.len() / 4) as u64);
        let cached_tokens = if rng.chance_pct(40) {
            input_tokens / 2
        } else {
            0
        };
        let ttft_ms = rng.next_range(45, 240) as u64;
        let gen_ms = ((output_tokens * 1000) / (rng.next_range(55, 140) as u64)).max(10);
        let total_ms = ttft_ms + gen_ms;

        Message {
            id,
            conversation_id,
            parent_id,
            role: Role::Assistant,
            content,
            reasoning,
            model_id: Some(model_id.to_owned()),
            provider_id: Some(provider),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_tokens,
            }),
            latency: Some(ResponseLatency::from_metrics(
                ttft_ms,
                total_ms,
                output_tokens,
            )),
            created_at,
            status: MessageStatus::Complete,
        }
    }
}

fn generate_user_prompt(rng: &mut DeterministicRng, depth: usize, compact_mode: bool) -> String {
    let fallback_verb = &FOLLOWUP_VERBS[0];
    let verb = *rng.pick(FOLLOWUP_VERBS, fallback_verb);
    let fallback_topic = &TOPICS[0];
    let &(topic, tag, symbol) = rng.pick(TOPICS, fallback_topic);

    // 70% short 1-line prompts; 30% 2-paragraph context-rich prompts.
    if compact_mode || rng.chance_pct(70) {
        format!("{verb} {topic} using `{symbol}` (turn {depth}, module `{tag}`).")
    } else {
        let p = *rng.pick(PROSE_PARAGRAPHS, &PROSE_PARAGRAPHS[0]);
        format!(
            "{verb} {topic} around `{symbol}` (turn {depth}, subsystem `{tag}`).\n\nContext from profiling:\n{p}"
        )
    }
}

fn generate_assistant_reply(
    rng: &mut DeterministicRng,
    depth: usize,
    compact_mode: bool,
) -> String {
    let fallback_topic = &TOPICS[0];
    let &(topic, tag, symbol) = rng.pick(TOPICS, fallback_topic);

    if compact_mode {
        let p = *rng.pick(PROSE_PARAGRAPHS, &PROSE_PARAGRAPHS[0]);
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
        let p = *rng.pick(PROSE_PARAGRAPHS, &PROSE_PARAGRAPHS[0]);
        out.push_str(p);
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
fn generate_fenced_code_block(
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

fn timestamp_from_offset_us(offset_us: i64) -> DateTime<Utc> {
    let secs = BASE_EPOCH_SECS + offset_us.div_euclid(1_000_000);
    let micros = offset_us.rem_euclid(1_000_000) as u32;
    Utc.timestamp_opt(secs, micros * 1_000)
        .single()
        .unwrap_or_default()
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let first_line = input.lines().next().unwrap_or("");
    let mut chars = first_line.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

// ============================================================================
// Exporters: SQLite WAL + FTS5, Portable Shale JSON, and ChatGPT Export JSON
// ============================================================================

/// Opens a SQLite database at `path` and configures Shale's required WAL & safety pragmas.
pub fn open_configured_sqlite(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("failed to open SQLite database at {}", path.display()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA cache_size = -64000;
         PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456;",
    )
    .context("failed to apply SQLite WAL and safety pragmas")?;
    Ok(conn)
}

/// Initializes Shale's conversations, messages, and FTS5 `porter unicode61` virtual table + sync triggers.
pub fn init_sqlite_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS folders (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            sort_order INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS conversations (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            folder_id TEXT REFERENCES folders(id) ON DELETE SET NULL,
            pinned INTEGER NOT NULL DEFAULT 0,
            preset_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            active_leaf TEXT
        );

        CREATE TABLE IF NOT EXISTS messages (
            id TEXT PRIMARY KEY,
            conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            parent_id TEXT,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            reasoning TEXT,
            model_id TEXT,
            provider_id TEXT,
            attachments_json TEXT NOT NULL DEFAULT '[]',
            tool_calls_json TEXT NOT NULL DEFAULT '[]',
            usage_json TEXT,
            latency_json TEXT,
            status_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_messages_conversation_created
            ON messages(conversation_id, created_at ASC);

        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            content,
            content='messages',
            content_rowid='rowid',
            tokenize='porter unicode61'
        );

        CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
            INSERT INTO messages_fts(rowid, content)
            VALUES (new.rowid, new.content);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, content)
            VALUES ('delete', old.rowid, old.content);
        END;

        CREATE TRIGGER IF NOT EXISTS messages_au AFTER UPDATE OF content ON messages BEGIN
            INSERT INTO messages_fts(messages_fts, rowid, content)
            VALUES ('delete', old.rowid, old.content);
            INSERT INTO messages_fts(rowid, content)
            VALUES (new.rowid, new.content);
        END;",
    )
    .context("failed to initialize Shale SQLite + FTS5 schema")
}

/// Streams a deterministic dataset directly into a configured SQLite WAL + FTS5 database.
///
/// Returns `(conversation_count, message_count)`.
pub fn seed_sqlite_database(config: SeedConfig, db_path: &Path) -> Result<(usize, usize)> {
    let mut conn = open_configured_sqlite(db_path)?;
    init_sqlite_schema(&conn)?;

    let folders = generate_folders(config.seed);
    {
        let tx = conn.transaction().context("begin folders transaction")?;
        for folder in &folders {
            tx.execute(
                "INSERT OR REPLACE INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)",
                params![folder.id.to_string(), folder.name, folder.sort_order],
            )?;
        }
        tx.commit().context("commit folders transaction")?;
    }

    let mut total_convs = 0usize;
    let mut total_msgs = 0usize;

    let tx = conn.transaction().context("begin seed batch transaction")?;
    {
        let mut insert_conv = tx.prepare(
            "INSERT INTO conversations (id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut insert_msg = tx.prepare(
            "INSERT INTO messages (
                id, conversation_id, parent_id, role, content, reasoning, model_id, provider_id,
                attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '[]', '[]', ?9, ?10, ?11, ?12)",
        )?;

        for_each_seeded_conversation(config, |seeded| {
            let c = &seeded.conversation;
            insert_conv.execute(params![
                c.id.to_string(),
                c.title,
                c.folder_id.map(|f| f.to_string()),
                i32::from(c.pinned),
                c.preset_id.map(|p| p.to_string()),
                c.created_at.to_rfc3339(),
                c.updated_at.to_rfc3339(),
                c.active_leaf.map(|m| m.to_string()),
            ])?;

            for m in &seeded.messages {
                let provider_str = m
                    .provider_id
                    .map(|p| serde_json::to_string(&p))
                    .transpose()?;
                let usage_json = m.usage.map(|u| serde_json::to_string(&u)).transpose()?;
                let latency_json = m.latency.map(|l| serde_json::to_string(&l)).transpose()?;
                let status_json = serde_json::to_string(&m.status)?;

                insert_msg.execute(params![
                    m.id.to_string(),
                    m.conversation_id.to_string(),
                    m.parent_id.map(|p| p.to_string()),
                    m.role.to_string(),
                    m.content,
                    m.reasoning,
                    m.model_id,
                    provider_str,
                    usage_json,
                    latency_json,
                    status_json,
                    m.created_at.to_rfc3339(),
                ])?;
            }

            total_convs += 1;
            total_msgs += seeded.messages.len();
            Ok(())
        })?;
    }
    tx.commit().context("commit seeded SQLite database")?;

    conn.execute(
        "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
        [],
    )
    .context("optimize FTS5 index after bulk seed")?;

    Ok((total_convs, total_msgs))
}

/// Sanitizes arbitrary user search input into a safe FTS5 `MATCH` expression that
/// never triggers `fts5: syntax error` on quotes, hyphens, colons, or unbalanced operators.
#[must_use]
pub fn sanitize_fts5_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Preserve explicit balanced double-quoted phrase queries when clean.
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && trimmed.len() > 2
        && !trimmed[1..trimmed.len() - 1].contains('"')
    {
        let inner: String = trimmed[1..trimmed.len() - 1]
            .chars()
            .map(|ch| {
                if ch.is_alphanumeric() || ch.is_whitespace() || ch == '_' {
                    ch
                } else {
                    ' '
                }
            })
            .collect();
        let normalized: Vec<&str> = inner.split_whitespace().collect();
        if !normalized.is_empty() {
            return Some(format!("\"{}\"", normalized.join(" ")));
        }
    }

    let mut clauses = Vec::new();
    for raw_tok in trimmed.split_whitespace() {
        let has_prefix_star = raw_tok.ends_with('*') && raw_tok.len() > 1;
        let cleaned: String = raw_tok
            .chars()
            .filter(|ch| ch.is_alphanumeric() || *ch == '_')
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let upper = cleaned.to_ascii_uppercase();
        if matches!(upper.as_str(), "AND" | "OR" | "NOT" | "NEAR") {
            clauses.push(format!("\"{cleaned}\""));
        } else if has_prefix_star {
            clauses.push(format!("{cleaned}*"));
        } else {
            clauses.push(format!("\"{cleaned}\""));
        }
    }

    (!clauses.is_empty()).then(|| clauses.join(" "))
}

/// Executes a ranked FTS5 top-N query (`ORDER BY rank LIMIT ?2`) and builds highlighted
/// excerpts for only the winning rows, mapping results into [`SearchHit`].
pub fn execute_fts5_search(
    conn: &Connection,
    raw_query: &str,
    limit: usize,
) -> Result<Vec<SearchHit>> {
    let Some(fts_expr) = sanitize_fts5_query(raw_query) else {
        return Ok(Vec::new());
    };
    let highlight_terms: Vec<String> = raw_query
        .split_whitespace()
        .flat_map(|raw| {
            let trimmed = raw.trim_matches('"').trim_end_matches('*');
            trimmed
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|p| !p.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        })
        .collect();

    let mut stmt = conn.prepare_cached(
        "WITH top_hits AS MATERIALIZED (
             SELECT rowid AS fts_rowid, rank AS fts_rank
             FROM messages_fts
             WHERE messages_fts MATCH ?1
             ORDER BY rank
             LIMIT ?2
         )
         SELECT
            m.conversation_id,
            c.title,
            m.id,
            m.content,
            m.role,
            m.created_at
         FROM top_hits t
         JOIN messages m ON m.rowid = t.fts_rowid
         JOIN conversations c ON c.id = m.conversation_id
         ORDER BY t.fts_rank ASC",
    )?;

    let mut rows = stmt.query(params![fts_expr, limit as i64])?;
    let mut hits = Vec::new();

    while let Some(row) = rows.next()? {
        let conv_id_s: String = row.get(0)?;
        let conv_title: String = row.get(1)?;
        let msg_id_s: String = row.get(2)?;
        let content: String = row.get(3)?;
        let role_s: String = row.get(4)?;
        let created_s: String = row.get(5)?;

        let snippet = format_excerpt(&content, &highlight_terms, 16);
        let conversation_id = ConversationId::parse_str(&conv_id_s)
            .with_context(|| format!("invalid conversation UUID in FTS5 hit: {conv_id_s}"))?;
        let message_id = MessageId::parse_str(&msg_id_s)
            .with_context(|| format!("invalid message UUID in FTS5 hit: {msg_id_s}"))?;
        let role = match role_s.as_str() {
            "system" => Role::System,
            "assistant" => Role::Assistant,
            "tool" => Role::Tool,
            _ => Role::User,
        };
        let created_at = DateTime::parse_from_rfc3339(&created_s)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_default();

        hits.push(SearchHit {
            conversation_id,
            conversation_title: conv_title,
            message_id,
            snippet,
            role,
            created_at,
        });
    }

    Ok(hits)
}

fn format_excerpt(content: &str, terms: &[String], max_tokens: usize) -> String {
    let words: Vec<&str> = content.split_whitespace().collect();
    if words.is_empty() {
        return String::new();
    }
    let window = max_tokens.max(1);
    let matches_term = |w: &str| {
        let cleaned: String = w
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '_')
            .flat_map(char::to_lowercase)
            .collect();
        !cleaned.is_empty()
            && terms.iter().any(|t| {
                cleaned == *t
                    || cleaned.starts_with(t.as_str())
                    || (t.len() >= 4 && cleaned.len() >= 4 && t.starts_with(&cleaned))
            })
    };

    let first_match = words.iter().position(|w| matches_term(w)).unwrap_or(0);
    let start = first_match.saturating_sub(window / 3);
    let end = (start + window).min(words.len());
    let start = end.saturating_sub(window);

    let mut out = String::with_capacity(window * 10);
    if start > 0 {
        out.push('…');
    }
    for (idx, word) in words[start..end].iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if matches_term(word) {
            out.push('[');
            out.push_str(word);
            out.push(']');
        } else {
            out.push_str(word);
        }
    }
    if end < words.len() {
        out.push('…');
    }
    out
}

/// Writes the portable Shale JSON corpus to `out_path` via buffered streaming I/O.
pub fn export_portable_json(config: SeedConfig, out_path: &Path) -> Result<(usize, usize)> {
    let corpus = generate_corpus(config)?;
    let conv_count = corpus.total_conversations;
    let msg_count = corpus.total_messages;
    let file = File::create(out_path)
        .with_context(|| format!("failed to create portable JSON at {}", out_path.display()))?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, &corpus)
        .context("failed to serialize portable seed corpus")?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok((conv_count, msg_count))
}

#[derive(Debug, Serialize)]
struct ChatGptExportConversation {
    id: String,
    conversation_id: String,
    title: String,
    create_time: f64,
    update_time: f64,
    current_node: Option<String>,
    default_model_slug: String,
    is_archived: bool,
    mapping: BTreeMap<String, ChatGptExportNode>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportNode {
    id: String,
    parent: Option<String>,
    children: Vec<String>,
    message: Option<ChatGptExportMessage>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportMessage {
    id: String,
    author: ChatGptExportAuthor,
    create_time: f64,
    status: &'static str,
    end_turn: bool,
    recipient: &'static str,
    content: ChatGptExportContent,
    metadata: ChatGptExportMetadata,
}

#[derive(Debug, Serialize)]
struct ChatGptExportAuthor {
    role: String,
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportContent {
    content_type: &'static str,
    parts: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ChatGptExportMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    model_slug: Option<String>,
}

/// Streams a ChatGPT-format `conversations.json` archive preserving every branch node,
/// sibling order, and `current_node` so identical datasets can be imported into
/// Shale (`ImportChatGpt`), Cherry Studio, and Chatbox.
pub fn export_chatgpt_json(config: SeedConfig, out_path: &Path) -> Result<(usize, usize)> {
    let file = File::create(out_path)
        .with_context(|| format!("failed to create ChatGPT JSON at {}", out_path.display()))?;
    let mut writer = BufWriter::new(file);
    writer.write_all(b"[\n")?;

    let mut total_convs = 0usize;
    let mut total_msgs = 0usize;

    for_each_seeded_conversation(config, |seeded| {
        if total_convs > 0 {
            writer.write_all(b",\n")?;
        }
        let doc = to_chatgpt_conversation(&seeded);
        serde_json::to_writer(&mut writer, &doc)
            .context("failed to write ChatGPT conversation record")?;
        total_convs += 1;
        total_msgs += seeded.messages.len();
        Ok(())
    })?;

    writer.write_all(b"\n]\n")?;
    writer.flush()?;
    Ok((total_convs, total_msgs))
}

fn to_chatgpt_conversation(seeded: &SeededConversation) -> ChatGptExportConversation {
    let root_id = format!("client-created-root-{}", seeded.conversation.id);
    let mut children_by_parent: BTreeMap<Option<MessageId>, Vec<MessageId>> = BTreeMap::new();
    for msg in &seeded.messages {
        children_by_parent
            .entry(msg.parent_id)
            .or_default()
            .push(msg.id);
    }

    let mut mapping = BTreeMap::new();
    let root_children: Vec<String> = children_by_parent
        .get(&None)
        .map(|ids| ids.iter().map(ToString::to_string).collect())
        .unwrap_or_default();

    mapping.insert(
        root_id.clone(),
        ChatGptExportNode {
            id: root_id.clone(),
            parent: None,
            children: root_children,
            message: None,
        },
    );

    for msg in &seeded.messages {
        let id_str = msg.id.to_string();
        let parent_str = msg
            .parent_id
            .map_or_else(|| root_id.clone(), |pid| pid.to_string());
        let kids: Vec<String> = children_by_parent
            .get(&Some(msg.id))
            .map(|ids| ids.iter().map(ToString::to_string).collect())
            .unwrap_or_default();

        mapping.insert(
            id_str.clone(),
            ChatGptExportNode {
                id: id_str.clone(),
                parent: Some(parent_str),
                children: kids,
                message: Some(ChatGptExportMessage {
                    id: id_str,
                    author: ChatGptExportAuthor {
                        role: msg.role.to_string(),
                        name: None,
                    },
                    create_time: datetime_to_f64(msg.created_at),
                    status: "finished_successfully",
                    end_turn: true,
                    recipient: "all",
                    content: ChatGptExportContent {
                        content_type: "text",
                        parts: vec![msg.content.clone()],
                    },
                    metadata: ChatGptExportMetadata {
                        model_slug: msg.model_id.clone(),
                    },
                }),
            },
        );
    }

    let conv_id_str = seeded.conversation.id.to_string();
    ChatGptExportConversation {
        id: conv_id_str.clone(),
        conversation_id: conv_id_str,
        title: seeded.conversation.title.clone(),
        create_time: datetime_to_f64(seeded.conversation.created_at),
        update_time: datetime_to_f64(seeded.conversation.updated_at),
        current_node: seeded.conversation.active_leaf.map(|id| id.to_string()),
        default_model_slug: "gpt-4.1".to_owned(),
        is_archived: false,
        mapping,
    }
}

fn datetime_to_f64(dt: DateTime<Utc>) -> f64 {
    (dt.timestamp() as f64) + (f64::from(dt.timestamp_subsec_micros()) / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_generator_is_byte_for_byte_deterministic() {
        let cfg = SeedConfig::custom(DEFAULT_SEED, 250, 25);
        let a = generate_corpus(cfg).expect("first seed run");
        let b = generate_corpus(cfg).expect("second seed run");
        assert_eq!(a, b);
        assert_eq!(a.total_messages, 250);
        assert_eq!(a.total_conversations, 10);

        let json_a = serde_json::to_string(&a).expect("serialize a");
        let json_b = serde_json::to_string(&b).expect("serialize b");
        assert_eq!(json_a, json_b);
    }

    #[test]
    fn code_blocks_respect_15_to_80_line_bounds_across_all_languages() {
        for &lang in CodeLang::ALL {
            for target in [15usize, 32, 80] {
                let block = generate_fenced_code_block(lang, target, "sqlite", "wal", 4);
                let all_lines: Vec<&str> = block.lines().collect();
                // Opening ```lang + `target` inner lines + closing ```
                assert_eq!(all_lines.len(), target + 2);
                assert!(all_lines[0].starts_with("```"));
                assert_eq!(all_lines[all_lines.len() - 1], "```");
            }
        }
    }

    #[test]
    fn fts5_sanitizer_neutralizes_punctuation_and_operators() {
        assert_eq!(sanitize_fts5_query("   "), None);
        assert_eq!(
            sanitize_fts5_query("a-b OR NEAR( \"unbalanced"),
            Some("\"ab\" \"OR\" \"NEAR\" \"unbalanced\"".to_owned())
        );
        assert_eq!(
            sanitize_fts5_query("checkpoint* sqlite"),
            Some("checkpoint* \"sqlite\"".to_owned())
        );
        assert_eq!(
            sanitize_fts5_query("\"frame windows\""),
            Some("\"frame windows\"".to_owned())
        );
    }
}
