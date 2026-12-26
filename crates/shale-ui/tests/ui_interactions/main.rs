//! Headless GPUI interaction, keyboard ergonomics, and virtualization tests for `shale-ui`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

extern crate gpui_kit as gpui;

use std::sync::{Arc, Mutex};

use std::time::Instant;

use gpui_kit::base::Root;

use gpui_kit::component::ActiveTheme as _;

use gpui_kit::test::TestWindowExt as _;

use gpui_kit::{
    AppContext as _, Entity, Focusable as _, TestAppContext, WindowHandle, point, px, size,
};

use serde_json::json;

use shale_core::{
    AppCommand, ArenaColumn, ArenaSession, Conversation, ConversationTree, CoreEvent, CostPeriod,
    CostSummary, FolderSaveOutcome, FolderSettings, McpToolAnnotations, McpToolSpec, Message,
    MessageStatus, ModelCostBreakdown, ModelParams, NotificationLevel, ProviderKind,
    ResponseLatency, Role, SavePermission, StopReason, TokenUsage, ToolApprovalState,
    ToolCallRecord,
};

use shale_ui::{
    AppMode, CommandCallback, SettingsTab, ShaleRootView, apply_zed_theme_json,
    benchmark_10k_state, demo_showcase_state, register_keybindings,
};

#[path = "../common/layout_audit.rs"]
mod layout_audit;

mod accessible_roles;
mod activity;
mod approvals;
mod arena;
mod arena_context;
mod arena_controls;
mod artifact_pane;
mod branch_map;
mod chat;
mod chat_shortcuts;
mod cold_start;
mod compact_and_large_text;
mod composer;
mod composer_drafts;
mod context_limit_606;
mod cost_and_inspector;
mod damaged_database;
mod delete_confirm;
mod elicitation;
mod empty_states;
mod font_scaling;
mod helpers;
mod html_export;
mod images;
mod layout_and_chrome;
mod lazy_settings_inputs;
mod library;
mod local_models;
mod localization;
mod mcp_context;
mod menus;
mod message_attachments;
mod message_links;
mod model_picker;
mod over_budget;
mod overlays;
mod pointer_targets;
mod preset_lifecycle;
mod preset_routing;
mod provider_choice;
mod provider_error_recovery;
mod provider_setup;
mod quick_ask;
mod quick_ask_models;
mod ratings;
mod settings;
mod settings_mcp;
mod settings_prompts;
mod sidebar;
mod startup_error;
mod theme_docs;
mod themes_and_accessibility;
mod toasts;
mod voice;
