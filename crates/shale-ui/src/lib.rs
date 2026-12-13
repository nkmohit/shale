//! GPU-native GPUI views, virtualized chat timeline, arena, inspector, and theme layer for Shale.
//!
//! This crate never performs network or disk I/O; all side effects cross the
//! boundary via [`shale_core::AppCommand`] and [`shale_core::CoreEvent`].

extern crate gpui_kit as gpui;

pub mod actions;
pub mod state;
pub mod theme;
pub mod views;

pub use actions::register_keybindings;
pub use state::{
    AppMode, CommandCallback, CoreEventEffect, PerfMetrics, QuickAskState, SettingsTab,
    ShaleUiState, ToastMessage, benchmark_10k_state, demo_showcase_state,
};
pub use theme::{
    ShalePalette, apply_shale_dark, apply_shale_light, apply_shale_theme, apply_zed_theme_json,
    kbd_chip, provider_dot, provider_dot_color, shale_dark_tokens, shale_light_tokens,
    shale_strata_mark,
};
pub use views::ShaleRootView;
