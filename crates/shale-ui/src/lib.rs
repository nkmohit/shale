//! GPU-native GPUI views, virtualized chat timeline, arena, inspector, and theme layer for Shale.
//!
//! This crate never performs network or disk I/O; all side effects cross the
//! boundary via [`shale_core::AppCommand`] and [`shale_core::CoreEvent`].

extern crate gpui_kit as gpui;

pub mod actions;
pub mod activity;
pub mod menus;
pub mod motion;
pub mod state;
pub mod status;
pub mod theme;
pub mod views;

pub use actions::register_keybindings;
pub use activity::{ActivityEvent, ActivityMark, ActivitySource};
pub use menus::register_app_menus;
pub use state::{
    ActivePathNode, AppMode, ArenaColumnBadges, ArtifactPaneState, ArtifactViewMode,
    BUILTIN_PROVIDER_PRESETS, BUILTIN_SLASH_COMMANDS, CommandCallback, CoreEventEffect,
    FrameTimingTracker, InChatFindField, InChatFindMatch, KnowledgeCitation, KnowledgeFolder,
    MAX_CACHED_MESSAGE_CITATIONS, MIN_ARENA_COLUMNS, ModelPickerOption, ModelPickerTarget,
    PendingSend, PerfMetrics, ProviderPreset, QuickAskModelOption, QuickAskState, SendMode,
    SettingsTab, ShaleUiState, SidebarDisplayRow, SlashCommand, TOAST_ERROR_DURATION_MS,
    TOAST_INFO_DURATION_MS, TOAST_PROGRESS_DURATION_MS, TOAST_WARNING_DURATION_MS, ToastMessage,
    benchmark_10k_state, compute_arena_badges, default_toast_duration_ms, demo_math_mermaid_state,
    demo_showcase_state, filtered_slash_commands, find_case_insensitive_ranges,
    format_branch_preview, format_message_timestamp_in, format_message_timestamp_local,
    sanitized_export_filename, short_preset_label, strip_markdown_plain, word_count,
};
pub use status::{AnnouncementQueue, MAX_NOTIFICATION_LOG_ENTRIES, NotificationLogEntry};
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
pub use views::activity::register_system_notification_responses;
pub use views::overlays::parse_highlighted_snippet;
pub use views::startup_error::{StartupErrorAction, StartupErrorView};
pub use views::{McpFormTransport, NewWindowCallback, ShaleRootView};
