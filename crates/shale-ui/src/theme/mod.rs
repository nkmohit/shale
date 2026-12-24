//! Shale theme tokens, GPUI `Theme` integration, 8 built-in themes, Zed live import, and micro-primitives.
//!
//! All built-in themes maintain WCAG 2.1 AA contrast (`>= 4.5:1`) for primary text, muted labels,
//! `tertiary` metadata, and syntax tokens across their painted surfaces, with Indigo-tinted
//! popover shadows, focus rings, and tabular mono telemetry.

mod apply;
mod focus;
mod fonts;
mod format;
mod palette;
#[cfg(test)]
mod tests;
mod widgets;
mod zoom;

use gpui_kit::WindowAppearance;
use shale_core::{ShaleThemeTokens, builtin_community_themes};

pub(crate) use apply::sync_caret_blink;
pub use apply::{
    apply_shale_dark, apply_shale_light, apply_shale_theme, apply_shale_theme_with_scale,
    apply_shale_theme_with_typography, apply_typography_settings, apply_ui_font_scale,
    apply_zed_theme_json, is_shale_theme_applied,
};
pub use focus::{
    ShaleFocusRingConfig, ShaleFocusRingExt, focus_ring_inset_shadow, focus_ring_shadow,
    focus_ring_shadow_for, popover_shadow, set_always_visible_focus_rings_global,
    set_high_contrast_theme_global,
};
pub use fonts::{
    SYSTEM_UI_FONT_FAMILY, resolve_mono_font_family, resolve_sans_font_family,
    tabular_mono_features,
};
pub(crate) use format::format_count;
pub use format::{format_bytes, format_cost, format_known_usd, format_number, format_usd};
pub use palette::{
    ShalePalette, TEXT_TINT_MAX_OPACITY, TintedRowColors, core_rgba_to_hsla,
    hsla_contrast_ratio_over, hsla_to_core_rgba,
};
pub use widgets::{
    kbd_chip, mono_telemetry, platform_shortcut, provider_dot, provider_dot_color,
    provider_short_badge, shale_strata_mark, text_tooltip,
};
pub use zoom::{
    BASE_UI_FONT_SIZE_PX, MAX_UI_FONT_SCALE, MIN_UI_FONT_SCALE, UiFontScale, clamp_ui_font_scale,
    scaled_ui_px,
};

/// Returns the default Shale Dark tokens ([`ShaleThemeTokens::shale_dark`] is the single source of truth).
#[must_use]
pub fn shale_dark_tokens() -> ShaleThemeTokens {
    ShaleThemeTokens::shale_dark()
}

/// Returns the default Shale Light tokens ([`ShaleThemeTokens::shale_light`] is the single source of truth).
#[must_use]
pub fn shale_light_tokens() -> ShaleThemeTokens {
    ShaleThemeTokens::shale_light()
}

/// Returns all built-in themes (`Shale Dark`, `Shale Light`, `Shale High-Contrast Dark`,
/// `Shale High-Contrast Light`, `Catppuccin Mocha`, `Gruvbox Dark`, `Tokyo Night`, and
/// `Rosé Pine Dawn`) for the Appearance grid and Command Palette.
#[must_use]
pub fn builtin_all_themes() -> Vec<ShaleThemeTokens> {
    let mut themes = Vec::with_capacity(8);
    themes.push(shale_dark_tokens());
    themes.push(shale_light_tokens());
    themes.push(ShaleThemeTokens::shale_high_contrast_dark());
    themes.push(ShaleThemeTokens::shale_high_contrast_light());
    themes.extend(builtin_community_themes());
    themes
}

/// Resolves a built-in theme by exact display name without allocating all
/// built-in theme palettes on the hot startup path.
#[must_use]
pub fn builtin_theme_by_name(theme_name: &str) -> Option<ShaleThemeTokens> {
    match theme_name {
        "Shale Dark" => Some(shale_dark_tokens()),
        "Shale Light" => Some(shale_light_tokens()),
        "Shale High-Contrast Dark" => Some(ShaleThemeTokens::shale_high_contrast_dark()),
        "Shale High-Contrast Light" => Some(ShaleThemeTokens::shale_high_contrast_light()),
        other => builtin_community_themes()
            .into_iter()
            .find(|t| t.name == other),
    }
}

/// Returns `true` if `theme_name` refers to one of Shale's built-in WCAG AAA high-contrast palettes.
#[must_use]
pub fn is_high_contrast_theme_name(theme_name: &str) -> bool {
    matches!(
        theme_name,
        "Shale High-Contrast Dark" | "Shale High-Contrast Light"
    )
}

/// Returns `true` if the system asks for dark windows.
#[must_use]
pub fn system_appearance_is_dark(appearance: WindowAppearance) -> bool {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => true,
        WindowAppearance::Light | WindowAppearance::VibrantLight => false,
    }
}
