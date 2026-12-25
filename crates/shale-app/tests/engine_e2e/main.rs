//! End-to-end integration tests for [`ShaleEngine`] wired against
//! `shale-store`, `shale-providers`, `shale-mcp`, and `shale-bench`'s local
//! OpenAI-compatible mock SSE server (`127.0.0.1:0`).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::Duration;

use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine, seed_demo_data};

use shale_bench::{
    DEFAULT_SEED, MOCK_ARENA_MODELS, MockServerConfig, SeedConfig, expected_response_tokens,
    export_chatgpt_json, spawn_mock_server,
};

use shale_core::{
    AppCommand, ArenaTarget, CoreEvent, CostPeriod, ExportFormat, MessageStatus, ModelParams,
    NotificationLevel, ProviderConfig, ProviderKind, SecretKey, ToolApprovalState, WindowId,
};

use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;

mod arena_and_quick_ask;
mod arena_branching;
mod cancellation;
mod chat_and_branching;
mod context_limit_606;
mod elicitation;
mod folder_setup;
mod helpers;
mod image_generation;
mod local_models;
mod local_runtime;
mod multi_window;
mod new_profile_theme;
mod openrouter_live_prices;
mod output_limit;
mod over_context_compaction;
mod parallel_tool_calls;
mod preset_tool_scope;
mod provider_choice;
mod provider_fallback;
mod ratings;
mod reasoning_without_open_tag;
mod refused_background_requests;
mod request_snapshot;
mod running_work;
mod safety_stop;
mod tool_cancellation;
mod tool_guards;
mod tool_limits_and_cost;
mod usage_ledger;
