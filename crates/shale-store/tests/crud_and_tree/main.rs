#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};

use rusqlite::Connection;

use shale_core::{
    ArenaColumn, ArenaSession, AssistantPreset, Attachment, AttachmentId, AttachmentKind,
    Conversation, ConversationId, ConversationTree, Folder, FolderSettings, Message, MessageId,
    MessageStatus, ModelParams, PresetId, ProviderConfig, ProviderId, ProviderKind,
    ReasoningEffort, ResponseLatency, Role, TokenUsage, ToolApprovalState, ToolCallOutput,
    ToolCallRecord, builtin_presets, estimate_cost_for_model,
};

use shale_store::{MemorySecretStore, Store, StoreError};

use tempfile::tempdir;

mod arena_leaderboard;
mod cost_and_perf;
mod tree_and_crud;

fn mem_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store")
}
