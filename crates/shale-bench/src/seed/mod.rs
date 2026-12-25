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

mod corpus;
mod export;
mod sqlite;
#[cfg(test)]
mod tests;
mod text;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shale_core::{Conversation, ConversationSummary, ConversationTree, Folder, Message, MessageId};
use uuid::Uuid;

pub use corpus::{
    for_each_seeded_conversation, generate_corpus, generate_folders, generate_single_branching_tree,
};
pub use export::{export_chatgpt_json, export_portable_json};
pub use sqlite::{
    execute_fts5_search, init_sqlite_schema, open_configured_sqlite, open_shale_store,
    sanitize_fts5_query, seed_sqlite_database,
};
pub use text::DEFAULT_FTS5_BENCH_QUERIES;
use text::truncate_chars;
pub(crate) use text::{CodeLang, PROSE_PARAGRAPHS, generate_fenced_code_block};

/// Default 64-bit deterministic seed (`"SHALE_B1"` in ASCII hex).
pub const DEFAULT_SEED: u64 = 0x5348_414C_455F_4231;

/// Fixed reference epoch (`2026-01-15T09:00:00Z`) so generated timestamps never depend on wall clock.
pub(crate) const BASE_EPOCH_SECS: i64 = 1_768_467_600;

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
            archived: self.conversation.archived,
            tags: self.conversation.tags.clone(),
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
