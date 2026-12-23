//! GPU-native GPUI views, virtualized chat timeline, arena, inspector, and theme layer for Shale.
//!
//! This crate never performs network or disk I/O; all side effects cross the
//! boundary via [`shale_core::AppCommand`] and [`shale_core::CoreEvent`].

extern crate gpui_kit as gpui;

pub mod actions;
mod context_gauge;
mod distinct_names;
pub mod menus;
pub mod motion;
pub mod state;
pub mod theme;
pub mod views;

pub use actions::register_keybindings;
pub use menus::register_app_menus;
pub use state::{
    ActivePathNode, AppMode, ArenaBranchPoint, ArenaColumnBadges, ArtifactPaneState,
    ArtifactViewMode, BUILTIN_PROVIDER_PRESETS, BUILTIN_SLASH_COMMANDS, CommandCallback,
    CoreEventEffect, DeleteTarget, FrameTimingTracker, InChatFindField, InChatFindMatch,
    KnowledgeCitation, KnowledgeFolder, KnowledgeIndexProgress, MAX_CACHED_MESSAGE_CITATIONS,
    MIN_ARENA_COLUMNS, ModelPickerOption, ModelPickerTarget, PendingDelete, PendingSend,
    PendingSendDispatch, PerfMetrics, ProviderPreset, QuickAskModelOption, QuickAskState, SendMode,
    SettingsTab, ShaleUiState, SidebarDisplayRow, SlashCommand, SlashMenuItem,
    TOAST_ERROR_DURATION_MS, TOAST_INFO_DURATION_MS, TOAST_PROGRESS_DURATION_MS,
    TOAST_WARNING_DURATION_MS, ToastMessage, benchmark_10k_state, compute_arena_badges,
    default_toast_duration_ms, demo_math_mermaid_state, demo_showcase_state,
    filtered_slash_commands, find_case_insensitive_ranges, format_branch_preview,
    format_message_timestamp_in, format_message_timestamp_local,
    next_create_conversation_request_id, sanitized_export_filename, short_preset_label,
    strip_markdown_plain, word_count,
};
pub use theme::{
    SYSTEM_UI_FONT_FAMILY, ShaleFocusRingConfig, ShaleFocusRingExt, ShalePalette, TintedRowColors,
    apply_shale_dark, apply_shale_light, apply_shale_theme, apply_shale_theme_with_scale,
    apply_shale_theme_with_typography, apply_typography_settings, apply_ui_font_scale,
    apply_zed_theme_json, builtin_all_themes, focus_ring_shadow, focus_ring_shadow_for,
    hsla_contrast_ratio_over, hsla_to_core_rgba, is_high_contrast_theme_name, kbd_chip,
    mono_telemetry, popover_shadow, provider_dot, provider_dot_color, resolve_mono_font_family,
    resolve_sans_font_family, set_always_visible_focus_rings_global,
    set_high_contrast_theme_global, shale_dark_tokens, shale_light_tokens, shale_strata_mark,
    tabular_mono_features,
};
pub use views::damaged_database::{DamagedDatabaseAction, DamagedDatabaseView, DamagedHistory};
pub use views::overlays::parse_highlighted_snippet;
pub use views::quick_ask::STANDALONE_QUICK_ASK_MIN_SIZE;
pub use views::startup_error::{StartupErrorAction, StartupErrorView};
pub use views::{McpFormTransport, NewWindowCallback, RssVisibilityCallback, ShaleRootView};
