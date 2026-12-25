//! GPU-native GPUI views, virtualized chat timeline, arena, inspector, and theme layer for Shale.
//!
//! This crate never performs network or disk I/O; all side effects cross the
//! boundary via [`shale_core::AppCommand`] and [`shale_core::CoreEvent`].

#![forbid(unsafe_code)]
// `clippy.toml` in this crate lists the I/O that it must not perform.
#![deny(clippy::disallowed_methods, clippy::disallowed_types)]

extern crate gpui_kit as gpui;

pub mod actions;
pub mod activity;
pub mod bench_probe;
mod context_gauge;
mod distinct_names;
mod error_presentation;
mod fallback;
pub mod folder_setup;
pub mod i18n;
pub mod local_models;
pub mod menus;
mod model_picker;
pub mod motion;
mod plain_text;
mod provider_choice;
mod provider_routing;
mod selection;
pub mod state;
pub mod status;
pub mod theme;
pub mod views;

pub use actions::{
    KeymapIssue, apply_keybindings, file_keymap_overrides, in_app_shortcuts,
    in_app_shortcuts_with_overrides, register_keybindings, set_file_keymap_overrides,
};
pub use activity::{ActivityEvent, ActivityMark, ActivitySource};
pub use bench_probe::{
    ActiveScrollStall, ContinuousScrollCapture, DEFAULT_CONTINUOUS_SCROLL_FRAMES,
    DEFAULT_CONTINUOUS_SCROLL_PX_PER_FRAME, DEFAULT_DISCRETE_INPUT_GAP_MS,
    DEFAULT_DISCRETE_SCROLL_STEPS, DEFAULT_KEYSTROKE_SAMPLES, DEFAULT_KEYSTROKE_WARMUP,
    DEFAULT_MAX_WAIT_FRAMES_PER_INPUT, DEFAULT_SCROLL_WARMUP_STEPS, DEFAULT_STALL_THRESHOLD_MS,
    KEYSTROKE_DISPATCH_NATIVE, NATIVE_LATENCY_SCHEMA_VERSION, NativeLatencyBenchConfig,
    NativeLatencyCapture, NativeLatencyCompleteCallback, NativeLatencyProbe, NativeLatencySample,
    PRESENT_BOUNDARY_METHOD, SCROLL_DISPATCH_NATIVE, SystemFrameLimit, active_stall_threshold_ms,
    dropped_frame_threshold_ms, input_phase_offset,
};
pub use menus::register_app_menus;
pub use model_picker::{ModelPickerCatalog, ModelPickerMatches, ModelPickerRow};
pub use plain_text::{strip_markdown_plain, try_strip_markdown_plain};
pub use selection::AnswerSource;
pub use state::{
    ActivePathNode, AppMode, ArenaBranchPoint, ArenaColumnBadges, ArtifactPaneState,
    ArtifactViewMode, BUILTIN_PROVIDER_PRESETS, BUILTIN_SLASH_COMMANDS, CommandCallback,
    CoreEventEffect, DeleteTarget, FrameTimingTracker, InChatFindField, InChatFindMatch,
    KnowledgeCitation, KnowledgeFolder, KnowledgeIndexProgress, MAX_CACHED_MESSAGE_CITATIONS,
    MAX_QUICK_ASK_HISTORY, MIN_ARENA_COLUMNS, McpToolPermission, ModelPickerOption,
    ModelPickerTarget, PendingDelete, PendingSend, PerfMetrics, ProviderPreset,
    QuickAskHistoryEntry, QuickAskModelOption, QuickAskState, SendMode, SettingsTab, ShaleUiState,
    SidebarDisplayRow, SidebarFocusTarget, SidebarSection, SlashCommand, SlashMenuItem,
    TOAST_ERROR_DURATION_MS, TOAST_INFO_DURATION_MS, TOAST_PROGRESS_DURATION_MS,
    TOAST_WARNING_DURATION_MS, ToastMessage, benchmark_10k_state, compute_arena_badges,
    default_toast_duration_ms, demo_math_mermaid_state, demo_showcase_state,
    filtered_slash_commands, find_case_insensitive_ranges, format_branch_preview,
    format_message_timestamp_in, format_message_timestamp_local,
    next_create_conversation_request_id, sanitized_export_filename, short_preset_label, word_count,
};
pub use status::{AnnouncementQueue, MAX_NOTIFICATION_LOG_ENTRIES, NotificationLogEntry};
pub use theme::{
    BASE_UI_FONT_SIZE_PX, MAX_UI_FONT_SCALE, MIN_UI_FONT_SCALE, SYSTEM_UI_FONT_FAMILY,
    ShaleFocusRingConfig, ShaleFocusRingExt, ShalePalette, TintedRowColors, UiFontScale,
    apply_shale_dark, apply_shale_light, apply_shale_theme, apply_shale_theme_with_scale,
    apply_shale_theme_with_typography, apply_typography_settings, apply_ui_font_scale,
    apply_zed_theme_json, builtin_all_themes, builtin_theme_by_name, clamp_ui_font_scale,
    focus_ring_inset_shadow, focus_ring_shadow, focus_ring_shadow_for, hsla_contrast_ratio_over,
    hsla_to_core_rgba, is_high_contrast_theme_name, is_shale_theme_applied, kbd_chip,
    mono_telemetry, popover_shadow, provider_dot, provider_dot_color, resolve_mono_font_family,
    resolve_sans_font_family, scaled_ui_px, set_always_visible_focus_rings_global,
    set_high_contrast_theme_global, shale_dark_tokens, shale_light_tokens, shale_strata_mark,
    tabular_mono_features,
};
pub use views::activity::register_system_notification_responses;
pub use views::composer_drafts::flush_composer_drafts;
pub use views::damaged_database::{DamagedDatabaseAction, DamagedDatabaseView, DamagedHistory};
pub use views::overlays::parse_highlighted_snippet;
pub use views::quick_ask::STANDALONE_QUICK_ASK_MIN_SIZE;
pub use views::startup_error::{StartupErrorAction, StartupErrorView};
pub use views::{
    KeyRepeatProbe, McpFormTransport, NewWindowCallback, PromoteQuickAskCallback,
    RssVisibilityCallback, ShaleRootView, SidebarMetrics, save_open_rating_notes,
    set_key_repeat_probe,
};
