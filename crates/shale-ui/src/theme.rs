//! Shale theme tokens, GPUI `Theme` integration, 8 built-in themes, Zed live import, and micro-primitives.
//!
//! All built-in themes maintain WCAG 2.1 AA contrast (`>= 4.5:1`) for primary text, muted labels,
//! `tertiary` metadata, and syntax tokens across their painted surfaces, with Indigo-tinted
//! popover shadows, focus rings, and tabular mono telemetry.

use std::sync::{Arc, LazyLock};

use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle};
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeColor, ThemeMode, box_shadow};
use gpui_kit::{
    AnyView, App, BoxShadow, Div, FontFeatures, FontWeight, Hsla, Rgba, SharedString, Styled as _,
    Window, div, hsla, prelude::*, px, rgb, rgba,
};
use serde_json::json;
use shale_core::{
    CoreResult, ProviderKind, RgbaColor, ShaleThemeTokens, ThemeAppearance,
    builtin_community_themes, contrasting_accent_foreground, import_zed_theme_json,
};

static TABULAR_MONO_FEATURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".into(), 1), ("zero".into(), 1)])));

/// Returns OpenType `tnum` + `zero` features for aligned tabular numerals with slashed zeros.
#[must_use]
pub fn tabular_mono_features() -> FontFeatures {
    TABULAR_MONO_FEATURES.clone()
}

/// Returns the default Shale Dark tokens with the unified cool-slate stone palette.
#[must_use]
pub fn shale_dark_tokens() -> ShaleThemeTokens {
    let mut tokens = ShaleThemeTokens::shale_dark();
    tokens.name = "Shale Dark".into();
    tokens.appearance = ThemeAppearance::Dark;
    tokens.background = RgbaColor::rgb(0x0F, 0x10, 0x13);
    tokens.surface = RgbaColor::rgb(0x13, 0x14, 0x18);
    tokens.elevated_surface = RgbaColor::rgb(0x1E, 0x20, 0x26);
    tokens.border = RgbaColor::rgb(0x25, 0x27, 0x2E);
    tokens.border_subtle = RgbaColor::rgb(0x1D, 0x1F, 0x25);
    tokens.text = RgbaColor::rgb(0xE8, 0xE9, 0xED);
    tokens.text_muted = RgbaColor::rgb(0x97, 0x9B, 0xA8);
    tokens.text_accent = RgbaColor::rgb(0x95, 0xA2, 0xFF);
    tokens.accent = RgbaColor::rgb(0x7C, 0x8C, 0xFF);
    tokens.accent_foreground = RgbaColor::rgb(0x0F, 0x10, 0x13);
    tokens.selection = RgbaColor::rgba(0x7C, 0x8C, 0xFF, 0x33);
    tokens.success = RgbaColor::rgb(0x4F, 0xD1, 0x8B);
    tokens.warning = RgbaColor::rgb(0xE8, 0xB0, 0x4B);
    tokens.error = RgbaColor::rgb(0xF0, 0x6A, 0x6A);
    tokens.syntax.keyword = RgbaColor::rgb(0xB7, 0x9C, 0xFF);
    tokens.syntax.string = RgbaColor::rgb(0x9B, 0xD8, 0xA4);
    tokens.syntax.comment = RgbaColor::rgb(0x84, 0x88, 0x95);
    tokens.syntax.function = RgbaColor::rgb(0x8F, 0xB4, 0xFF);
    tokens.syntax.type_name = RgbaColor::rgb(0x6F, 0xD3, 0xC7);
    tokens.syntax.number = RgbaColor::rgb(0xF0, 0xA4, 0x6A);
    tokens.syntax.operator = RgbaColor::rgb(0xA9, 0xAD, 0xB8);
    tokens.syntax.constant = RgbaColor::rgb(0xF2, 0xC2, 0x7B);
    tokens.syntax.variable = RgbaColor::rgb(0xDA, 0xDC, 0xE2);
    tokens.syntax.punctuation = RgbaColor::rgb(0x8A, 0x8F, 0x9C);
    tokens
}

/// Returns the default Shale Light tokens with unified warm-stone ink (`#1B1A17` / `#575651`).
#[must_use]
pub fn shale_light_tokens() -> ShaleThemeTokens {
    let mut tokens = ShaleThemeTokens::shale_light();
    tokens.name = "Shale Light".into();
    tokens.appearance = ThemeAppearance::Light;
    tokens.background = RgbaColor::rgb(0xFF, 0xFF, 0xFF);
    tokens.surface = RgbaColor::rgb(0xF6, 0xF6, 0xF4);
    tokens.elevated_surface = RgbaColor::rgb(0xE9, 0xE9, 0xE6);
    tokens.border = RgbaColor::rgb(0xE3, 0xE3, 0xDF);
    tokens.border_subtle = RgbaColor::rgb(0xED, 0xED, 0xEA);
    tokens.text = RgbaColor::rgb(0x1B, 0x1A, 0x17);
    tokens.text_muted = RgbaColor::rgb(0x57, 0x56, 0x51);
    tokens.text_accent = RgbaColor::rgb(0x3B, 0x45, 0xC2);
    tokens.accent = RgbaColor::rgb(0x4A, 0x55, 0xD6);
    tokens.accent_foreground = RgbaColor::rgb(0xFF, 0xFF, 0xFF);
    tokens.selection = RgbaColor::rgba(0x4A, 0x55, 0xD6, 0x26);
    tokens.success = RgbaColor::rgb(0x1A, 0x76, 0x45);
    tokens.warning = RgbaColor::rgb(0x90, 0x5C, 0x15);
    tokens.error = RgbaColor::rgb(0xBF, 0x33, 0x33);
    tokens.syntax.keyword = RgbaColor::rgb(0x69, 0x3F, 0xCC);
    tokens.syntax.string = RgbaColor::rgb(0x28, 0x73, 0x47);
    tokens.syntax.comment = RgbaColor::rgb(0x66, 0x65, 0x60);
    tokens.syntax.function = RgbaColor::rgb(0x30, 0x46, 0xC9);
    tokens.syntax.type_name = RgbaColor::rgb(0x0E, 0x74, 0x6A);
    tokens.syntax.number = RgbaColor::rgb(0xA6, 0x4F, 0x16);
    tokens.syntax.operator = RgbaColor::rgb(0x4A, 0x49, 0x44);
    tokens.syntax.constant = RgbaColor::rgb(0x98, 0x58, 0x0F);
    tokens.syntax.variable = RgbaColor::rgb(0x1B, 0x1A, 0x17);
    tokens.syntax.punctuation = RgbaColor::rgb(0x65, 0x64, 0x5E);
    tokens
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

/// Returns `true` if `theme_name` refers to one of Shale's built-in WCAG AAA high-contrast palettes.
#[must_use]
pub fn is_high_contrast_theme_name(theme_name: &str) -> bool {
    matches!(
        theme_name,
        "Shale High-Contrast Dark" | "Shale High-Contrast Light"
    )
}

/// Converts a core [`RgbaColor`] to GPUI [`Hsla`].
#[must_use]
pub fn core_rgba_to_hsla(c: RgbaColor) -> Hsla {
    let packed = ((u32::from(c.r)) << 24)
        | ((u32::from(c.g)) << 16)
        | ((u32::from(c.b)) << 8)
        | u32::from(c.a);
    rgba(packed).into()
}

/// Converts a GPUI [`Hsla`] color to an 8-bit sRGBA [`RgbaColor`].
#[must_use]
pub fn hsla_to_core_rgba(c: Hsla) -> RgbaColor {
    let rgba = Rgba::from(c);
    let to_u8 = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    RgbaColor::rgba(to_u8(rgba.r), to_u8(rgba.g), to_u8(rgba.b), to_u8(rgba.a))
}

/// Computes the WCAG 2.1 contrast ratio (`1.0..=21.0`) of `fg` composited over `bg` in sRGB.
#[must_use]
pub fn hsla_contrast_ratio_over(fg: Hsla, bg: Hsla) -> f64 {
    let composited_fg = hsla_to_core_rgba(bg.blend(fg));
    let opaque_bg = hsla_to_core_rgba(bg);
    composited_fg.contrast_ratio(opaque_bg)
}

/// Additional derived UI surface colors resolved from the active GPUI [`Theme`].
#[derive(Debug, Clone, Copy)]
pub struct ShalePalette {
    pub is_dark: bool,
    pub background: Hsla,
    pub surface: Hsla,
    pub sidebar_hover: Hsla,
    pub elevated: Hsla,
    pub popover: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub input_border: Hsla,
    pub foreground: Hsla,
    pub muted_foreground: Hsla,
    pub tertiary: Hsla,
    pub primary: Hsla,
    pub primary_hover: Hsla,
    pub primary_foreground: Hsla,
    pub ring: Hsla,
    pub selection: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    /// `warning` text for use on a [`ShalePalette::warning_tint`] fill. Plain `warning` is only
    /// tuned for opaque surfaces and can miss WCAG AA on a tint of itself.
    pub warning_on_tint: Hsla,
    pub danger: Hsla,
    pub info: Hsla,
    pub syntax_key: Hsla,
    pub syntax_string: Hsla,
    pub syntax_number: Hsla,
    pub syntax_punct: Hsla,
    /// True when High-Contrast theme or Always-Visible Focus Rings is active.
    pub high_visibility_focus_ring: bool,
    /// True when Always-Visible Focus Rings is enabled (rings also show on pointer focus).
    pub always_visible_focus_rings: bool,
}

/// Opacity of the success / danger tint behind added and removed diff rows.
const DIFF_ROW_TINT_OPACITY: f32 = 0.14;

/// Opacity of the accent tint behind the active diff hunk header.
const ACTIVE_HUNK_TINT_OPACITY: f32 = 0.16;

/// Strongest `warning` tint that small `warning_on_tint` text is painted on.
const WARNING_TINT_MAX_OPACITY: f32 = 0.14;

/// Opacity of the `warning` highlight behind inactive find-in-chat matches. Message text sits
/// on it, so it must stay light enough for WCAG AA in themes with a dark `warning`.
const FIND_MATCH_TINT_OPACITY: f32 = 0.25;

/// Colors of a row painted with a translucent tint, with small text kept readable on the
/// tint as composited over the opaque surface behind it.
#[derive(Debug, Clone, Copy)]
pub struct TintedRowColors {
    /// Translucent row background.
    pub tint: Hsla,
    /// Text in the tint's own hue, such as the `+` / `-` marker or the hunk header.
    pub accent_text: Hsla,
    /// Neutral metadata such as line numbers. `tertiary` is only tuned for opaque surfaces.
    pub muted_text: Hsla,
}

/// Global focus-ring accessibility preferences synced with the active theme and user settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShaleFocusRingConfig {
    pub high_contrast_theme: bool,
    pub always_visible_focus_rings: bool,
}

impl gpui_kit::Global for ShaleFocusRingConfig {}

/// Updates the global `always_visible_focus_rings` preference read by [`ShalePalette::from_app`].
pub fn set_always_visible_focus_rings_global(enabled: bool, cx: &mut App) {
    let mut cfg = cx
        .try_global::<ShaleFocusRingConfig>()
        .copied()
        .unwrap_or_default();
    cfg.always_visible_focus_rings = enabled;
    cx.set_global(cfg);
}

/// Updates the global high-contrast theme flag read by [`ShalePalette::from_app`].
pub fn set_high_contrast_theme_global(enabled: bool, cx: &mut App) {
    let mut cfg = cx
        .try_global::<ShaleFocusRingConfig>()
        .copied()
        .unwrap_or_default();
    cfg.high_contrast_theme = enabled;
    cx.set_global(cfg);
}

/// Theme colors that the derived text colors depend on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DerivedTextInputs {
    is_dark: bool,
    background: Hsla,
    surface: Hsla,
    elevated: Hsla,
    sidebar_hover: Hsla,
    popover: Hsla,
    muted: Hsla,
    foreground: Hsla,
    muted_foreground: Hsla,
    warning: Hsla,
}

impl DerivedTextInputs {
    fn from_theme(t: &Theme) -> Self {
        Self {
            is_dark: t.is_dark(),
            background: t.background,
            surface: t.sidebar,
            elevated: t.secondary,
            sidebar_hover: t.sidebar_accent,
            popover: t.popover,
            muted: t.muted,
            foreground: t.foreground,
            muted_foreground: t.muted_foreground,
            warning: t.warning,
        }
    }
}

/// Text colors found by a contrast search. [`ShalePalette::from_app`] runs for every rendered
/// row, so the search runs once when a theme is applied and the result is stored globally.
#[derive(Debug, Clone, Copy)]
struct DerivedTextColors {
    inputs: DerivedTextInputs,
    tertiary: Hsla,
    warning_on_tint: Hsla,
}

impl gpui_kit::Global for DerivedTextColors {}

impl DerivedTextColors {
    fn derive(inputs: DerivedTextInputs) -> Self {
        // Every opaque surface the views paint a warning tint over.
        let warning_tinted_surfaces = [
            inputs.background,
            inputs.surface,
            inputs.popover,
            inputs.muted,
        ]
        .map(|surface| surface.blend(inputs.warning.opacity(WARNING_TINT_MAX_OPACITY)));

        Self {
            inputs,
            tertiary: derive_theme_tertiary(&inputs),
            warning_on_tint: strengthen_toward_foreground(
                inputs.warning,
                inputs.foreground,
                &warning_tinted_surfaces,
            ),
        }
    }
}

/// Resolves the `tertiary` metadata color of a theme.
///
/// The default Shale themes use explicit WCAG AA tokens: dark `#838896` (>= 4.59:1 on elevated /
/// 5.19:1 on surface / 5.36:1 on bg) and light `#65645E` (>= 4.88:1 / 5.49:1 / 5.94:1). All other
/// built-in and imported themes derive the softest hue-faithful blend that still clears WCAG AA
/// (>= 4.5:1) against every painted surface.
fn derive_theme_tertiary(inputs: &DerivedTextInputs) -> Hsla {
    let (default_background, default_surface, default_tertiary) = if inputs.is_dark {
        (rgb(0x0F_10_13), rgb(0x13_14_18), rgb(0x83_88_96))
    } else {
        (rgb(0xFF_FF_FF), rgb(0xF6_F6_F4), rgb(0x65_64_5E))
    };
    if approx_hsla_eq(inputs.background, default_background.into())
        && approx_hsla_eq(inputs.surface, default_surface.into())
    {
        return default_tertiary.into();
    }

    derive_wcag_aa_tertiary(
        inputs.background,
        inputs.muted_foreground,
        inputs.foreground,
        &[
            inputs.background,
            inputs.surface,
            inputs.elevated,
            inputs.sidebar_hover,
            inputs.popover,
            inputs.muted,
        ],
        inputs.is_dark,
    )
}

impl ShalePalette {
    /// Derives the Shale palette from the active GPUI theme with WCAG AA `tertiary` contrast.
    #[must_use]
    pub fn from_app(cx: &App) -> Self {
        let t = cx.theme();
        let is_dark = t.is_dark();
        let inputs = DerivedTextInputs::from_theme(t);
        // The stored colors belong to one theme. If something else changed the theme since,
        // derive them here rather than return stale ones.
        let derived = cx
            .try_global::<DerivedTextColors>()
            .copied()
            .filter(|stored| stored.inputs == inputs)
            .unwrap_or_else(|| DerivedTextColors::derive(inputs));

        let (default_key, default_string, default_number, default_punct): (Hsla, Hsla, Hsla, Hsla) =
            if is_dark {
                (
                    rgb(0x8F_B4_FF).into(),
                    rgb(0x9B_D8_A4).into(),
                    rgb(0xF0_A4_6A).into(),
                    rgb(0x8A_8F_9C).into(),
                )
            } else {
                (
                    rgb(0x30_46_C9).into(),
                    rgb(0x28_73_47).into(),
                    rgb(0xA64F16).into(),
                    rgb(0x65_64_5E).into(),
                )
            };
        let hl_syntax = &t.highlight_theme.style.syntax;
        let syntax_key = hl_syntax
            .style("function")
            .and_then(|s| s.color)
            .unwrap_or(default_key);
        let syntax_string = hl_syntax
            .style("string")
            .and_then(|s| s.color)
            .unwrap_or(default_string);
        let syntax_number = hl_syntax
            .style("number")
            .and_then(|s| s.color)
            .unwrap_or(default_number);
        let syntax_punct = hl_syntax
            .style("punctuation")
            .and_then(|s| s.color)
            .unwrap_or(default_punct);

        let focus_cfg = cx
            .try_global::<ShaleFocusRingConfig>()
            .copied()
            .unwrap_or_default();
        let high_visibility_focus_ring =
            focus_cfg.always_visible_focus_rings || focus_cfg.high_contrast_theme;
        let always_visible_focus_rings = focus_cfg.always_visible_focus_rings;

        Self {
            is_dark,
            background: t.background,
            surface: t.sidebar,
            sidebar_hover: t.sidebar_accent,
            elevated: t.secondary,
            popover: t.popover,
            muted: t.muted,
            border: t.border,
            border_subtle: t.sidebar_border,
            input_border: t.input,
            foreground: t.foreground,
            muted_foreground: t.muted_foreground,
            tertiary: derived.tertiary,
            primary: t.primary,
            primary_hover: t.primary_hover,
            primary_foreground: t.primary_foreground,
            ring: t.ring,
            selection: t.selection,
            success: t.success,
            warning: t.warning,
            warning_on_tint: derived.warning_on_tint,
            danger: t.danger,
            info: t.info,
            syntax_key,
            syntax_string,
            syntax_number,
            syntax_punct,
            high_visibility_focus_ring,
            always_visible_focus_rings,
        }
    }

    /// Colors for an added (`success`) or removed (`danger`) diff row painted over `base`,
    /// the opaque surface behind the diff.
    #[must_use]
    pub fn diff_row_colors(self, accent: Hsla, base: Hsla) -> TintedRowColors {
        self.tinted_row_colors(accent, DIFF_ROW_TINT_OPACITY, base)
    }

    /// Colors for the active diff hunk header painted over `base`, the opaque surface behind it.
    #[must_use]
    pub fn active_hunk_colors(self, base: Hsla) -> TintedRowColors {
        self.tinted_row_colors(self.primary, ACTIVE_HUNK_TINT_OPACITY, base)
    }

    fn tinted_row_colors(self, accent: Hsla, tint_opacity: f32, base: Hsla) -> TintedRowColors {
        let tint = accent.opacity(tint_opacity);
        let painted = [base.blend(tint)];
        TintedRowColors {
            tint,
            accent_text: strengthen_toward_foreground(accent, self.foreground, &painted),
            muted_text: strengthen_toward_foreground(
                self.muted_foreground,
                self.foreground,
                &painted,
            ),
        }
    }

    /// Returns a `warning` background tint. `warning_on_tint` text stays readable on it, so the
    /// opacity is capped at the strongest tint that color is derived for.
    #[must_use]
    pub fn warning_tint(self, opacity: f32) -> Hsla {
        self.warning.opacity(opacity.min(WARNING_TINT_MAX_OPACITY))
    }

    /// Returns the highlight behind inactive find-in-chat matches, for `foreground` text.
    #[must_use]
    pub fn find_match_tint(self) -> Hsla {
        self.warning.opacity(FIND_MATCH_TINT_OPACITY)
    }

    /// Returns a hue-consistent modal overlay backdrop color.
    #[must_use]
    pub fn overlay_backdrop(self) -> Hsla {
        if self.is_dark {
            rgba(0x00_00_00_8C).into()
        } else {
            rgba(0x1B_1A_17_40).into()
        }
    }

    /// Returns the Indigo-tinted elevation shadow stack for modals, palettes, and floating cards.
    #[must_use]
    pub fn popover_shadow(self) -> Vec<BoxShadow> {
        popover_shadow(self)
    }

    /// Returns a zero-layout-shift 2px focus ring shadow tinted with the active accent.
    #[must_use]
    pub fn focus_ring_shadow(self) -> Vec<BoxShadow> {
        focus_ring_shadow(self)
    }
}

/// Contrast target for derived text colors: WCAG AA (`4.5:1`) plus a margin for 8-bit rounding.
const DERIVED_TEXT_MIN_CONTRAST: f64 = 4.55;

/// Returns the lowest contrast ratio of `text` against the opaque `surfaces`.
fn min_contrast_over(text: Hsla, surfaces: &[Hsla]) -> f64 {
    surfaces
        .iter()
        .map(|&surface| hsla_contrast_ratio_over(text, surface))
        .fold(f64::INFINITY, f64::min)
}

/// Derives a hue-faithful `tertiary` metadata color by softening `muted_fg` toward `bg`
/// only as far as WCAG 2.1 AA (`>= 4.5:1`) permits against every surface in `surfaces`.
fn derive_wcag_aa_tertiary(
    bg: Hsla,
    muted_fg: Hsla,
    foreground: Hsla,
    surfaces: &[Hsla],
    is_dark: bool,
) -> Hsla {
    let min_contrast = |candidate: Hsla| min_contrast_over(candidate, surfaces);

    let preferred_alpha = if is_dark { 0.84 } else { 0.86 };
    let preferred = bg.blend(muted_fg.opacity(preferred_alpha));
    if min_contrast(preferred) >= DERIVED_TEXT_MIN_CONTRAST {
        return preferred;
    }

    if min_contrast(muted_fg) >= DERIVED_TEXT_MIN_CONTRAST {
        let mut lo = preferred_alpha;
        let mut hi = 1.0_f32;
        let mut best = muted_fg;
        for _ in 0..16 {
            let mid = (lo + hi) * 0.5;
            let candidate = bg.blend(muted_fg.opacity(mid));
            if min_contrast(candidate) >= DERIVED_TEXT_MIN_CONTRAST {
                best = candidate;
                hi = mid;
            } else {
                lo = mid;
            }
        }
        return best;
    }

    strengthen_toward_foreground(muted_fg, foreground, surfaces)
}

/// Blends `text` toward `foreground` only as far as WCAG AA requires on every opaque surface in
/// `surfaces`. Returns `text` unchanged if it already passes, or if `foreground` itself fails.
fn strengthen_toward_foreground(text: Hsla, foreground: Hsla, surfaces: &[Hsla]) -> Hsla {
    let passes =
        |candidate: Hsla| min_contrast_over(candidate, surfaces) >= DERIVED_TEXT_MIN_CONTRAST;
    if passes(text) || !passes(foreground) {
        return text;
    }

    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut best = foreground;
    for _ in 0..16 {
        let mid = (lo + hi) * 0.5;
        let candidate = text.blend(foreground.opacity(mid));
        if passes(candidate) {
            best = candidate;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    best
}

fn approx_hsla_eq(a: Hsla, b: Hsla) -> bool {
    (a.h - b.h).abs() < 0.01 && (a.s - b.s).abs() < 0.01 && (a.l - b.l).abs() < 0.01
}

/// Returns a zero-layout-shift 2px focus ring shadow tinted with the active accent,
/// automatically using high-visibility contrast when High-Contrast theme or
/// Always-Visible Focus Rings is enabled on `p`.
#[must_use]
pub fn focus_ring_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    focus_ring_shadow_for(p, p.high_visibility_focus_ring)
}

/// Returns a zero-layout-shift 2px focus ring shadow, using high-opacity contrast when
/// `high_visibility` is enabled (high-contrast themes or Always-Visible Focus Rings).
#[must_use]
pub fn focus_ring_shadow_for(p: ShalePalette, high_visibility: bool) -> Vec<BoxShadow> {
    let alpha = if high_visibility { 0.90 } else { 0.35 };
    vec![box_shadow(0., 0., 0., 2., p.primary.opacity(alpha))]
}

/// Extension trait applying consistent `:focus-visible` and Always-Visible focus rings
/// across interactive Shale controls.
pub trait ShaleFocusRingExt: Sized {
    /// Applies a 2px accent border + focus ring shadow on `:focus-visible`, and also on
    /// `.focus(...)` (including pointer focus) when `p.always_visible_focus_rings` is enabled.
    fn shale_focus_ring(self, p: ShalePalette) -> Self;

    /// Applies a 2px focus ring shadow (without overriding border color) on `:focus-visible`,
    /// and also on `.focus(...)` when `p.always_visible_focus_rings` is enabled.
    fn shale_focus_ring_shadow_only(self, p: ShalePalette) -> Self;
}

impl<E> ShaleFocusRingExt for E
where
    E: gpui_kit::StatefulInteractiveElement,
{
    fn shale_focus_ring(self, p: ShalePalette) -> Self {
        let el =
            self.focus_visible(move |s| s.border_color(p.primary).shadow(focus_ring_shadow(p)));
        if p.always_visible_focus_rings {
            el.focus(move |s| {
                s.border_color(p.primary)
                    .shadow(focus_ring_shadow_for(p, true))
            })
        } else {
            el
        }
    }

    fn shale_focus_ring_shadow_only(self, p: ShalePalette) -> Self {
        let el = self.focus_visible(move |s| s.shadow(focus_ring_shadow(p)));
        if p.always_visible_focus_rings {
            el.focus(move |s| s.shadow(focus_ring_shadow_for(p, true)))
        } else {
            el
        }
    }
}

/// Returns Indigo-tinted layered shadows for floating modals, popovers, and Quick Ask.
#[must_use]
pub fn popover_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    if p.is_dark {
        vec![
            box_shadow(0., 2., 8., 0., rgba(0x09_0A_14_55).into()),
            box_shadow(0., 20., 56., -8., rgba(0x16_1B_38_88).into()),
            box_shadow(0., 0., 0., 1., rgba(0x7C_8C_FF_22).into()),
        ]
    } else {
        vec![
            box_shadow(0., 2., 6., 0., rgba(0x28_2F_66_10).into()),
            box_shadow(0., 18., 48., -8., rgba(0x28_2F_66_1C).into()),
        ]
    }
}

/// Applies the built-in Shale Dark theme to GPUI's global [`Theme`].
pub fn apply_shale_dark(cx: &mut App) {
    apply_shale_theme(&shale_dark_tokens(), cx);
}

/// Applies the built-in Shale Light theme to GPUI's global [`Theme`].
pub fn apply_shale_light(cx: &mut App) {
    apply_shale_theme(&shale_light_tokens(), cx);
}

/// Updates GPUI's global prose & mono font sizes live from a UI scale factor (`0.85`–`1.40`).
pub fn apply_ui_font_scale(scale: f32, cx: &mut App) {
    apply_typography_settings(14.0, 13.0, scale, cx);
}

/// Updates GPUI's global prose & mono font sizes live from explicit prose/code sizes and UI zoom scale.
pub fn apply_typography_settings(
    prose_size_px: f32,
    code_size_px: f32,
    ui_font_scale: f32,
    cx: &mut App,
) {
    let clamped_scale = if ui_font_scale.is_finite() {
        ui_font_scale.clamp(0.85, 1.40)
    } else {
        1.0
    };
    let base_prose = if prose_size_px.is_finite() {
        prose_size_px.clamp(12.0, 20.0)
    } else {
        14.0
    };
    let base_code = if code_size_px.is_finite() {
        code_size_px.clamp(11.0, 18.0)
    } else {
        13.0
    };
    let prose = (base_prose * clamped_scale).clamp(11.0, 28.0);
    let mono = (base_code * clamped_scale).clamp(10.0, 25.0);
    Theme::update(cx, |theme| {
        theme.font_size = px(prose);
        theme.mono_font_size = px(mono);
    });
}

/// Applies any [`ShaleThemeTokens`] (built-in or Zed-imported) atomically to GPUI's global [`Theme`].
///
/// Follows `gpui-kit`'s mutation contract: calls `Theme::change(mode, None, cx)` first,
/// then applies all token overrides and syntax highlighting in a single `Theme::update`.
pub fn apply_shale_theme(tokens: &ShaleThemeTokens, cx: &mut App) {
    apply_shale_theme_with_scale(tokens, 1.0, cx);
}

/// Applies any [`ShaleThemeTokens`] with an explicit UI font scale factor.
pub fn apply_shale_theme_with_scale(tokens: &ShaleThemeTokens, ui_font_scale: f32, cx: &mut App) {
    apply_shale_theme_with_typography(
        tokens,
        ui_font_scale,
        tokens.typography.prose_size_px,
        tokens.typography.code_size_px,
        cx,
    );
}

/// Applies any [`ShaleThemeTokens`] with explicit UI zoom scale, prose size, and code size.
pub fn apply_shale_theme_with_typography(
    tokens: &ShaleThemeTokens,
    ui_font_scale: f32,
    prose_size_px: f32,
    code_size_px: f32,
    cx: &mut App,
) {
    let is_dark = tokens.appearance == ThemeAppearance::Dark;
    let mode = if is_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };

    let is_high_contrast = is_high_contrast_theme_name(&tokens.name);
    Theme::change(mode, None, cx);
    set_high_contrast_theme_global(is_high_contrast, cx);

    let bg = core_rgba_to_hsla(tokens.background);
    let surface = core_rgba_to_hsla(tokens.surface);
    let elevated = core_rgba_to_hsla(tokens.elevated_surface);
    let border = core_rgba_to_hsla(tokens.border);
    let border_subtle = core_rgba_to_hsla(tokens.border_subtle);
    let fg = core_rgba_to_hsla(tokens.text);
    let muted_fg = core_rgba_to_hsla(tokens.text_muted);
    let accent = core_rgba_to_hsla(tokens.accent);
    let accent_fg = core_rgba_to_hsla(tokens.accent_foreground);
    let accent_hover = core_rgba_to_hsla(tokens.text_accent);
    let selection = core_rgba_to_hsla(tokens.selection);
    let success = core_rgba_to_hsla(tokens.success);
    let warning = core_rgba_to_hsla(tokens.warning);
    let danger = core_rgba_to_hsla(tokens.error);
    let info_rgba = if is_dark {
        RgbaColor::rgb(0x5A, 0xB8, 0xE8)
    } else if is_high_contrast {
        RgbaColor::rgb(0x1A, 0x54, 0x80)
    } else {
        RgbaColor::rgb(0x24, 0x6B, 0x9C)
    };
    let info = core_rgba_to_hsla(info_rgba);

    let (sidebar_hover, popover_bg, muted_bg, input_border, ring, scrollbar_thumb, overlay) =
        if is_dark {
            let is_default_dark = tokens.background == RgbaColor::rgb(0x0F, 0x10, 0x13)
                && tokens.surface == RgbaColor::rgb(0x13, 0x14, 0x18);
            if is_default_dark {
                (
                    rgb(0x1B_1D_22).into(),
                    rgb(0x17_19_1D).into(),
                    rgb(0x15_17_1B).into(),
                    rgb(0x2C_2F_37).into(),
                    rgba(0x7C_8C_FF_99).into(),
                    rgba(0xFF_FF_FF_1A).into(),
                    rgba(0x00_00_00_8C).into(),
                )
            } else {
                (
                    surface.blend(elevated.opacity(0.75)),
                    bg.blend(surface.opacity(0.65)),
                    bg.blend(surface.opacity(0.45)),
                    border.blend(fg.opacity(0.08)),
                    accent.opacity(0.60),
                    fg.opacity(0.14),
                    rgba(0x00_00_00_8C).into(),
                )
            }
        } else {
            let is_default_light = tokens.background == RgbaColor::rgb(0xFF, 0xFF, 0xFF)
                && tokens.surface == RgbaColor::rgb(0xF6, 0xF6, 0xF4);
            if is_default_light {
                (
                    rgb(0xED_ED_EA).into(),
                    rgb(0xFF_FF_FF).into(),
                    rgb(0xF7_F7_F5).into(),
                    rgb(0xD9_D9_D4).into(),
                    rgba(0x4A_55_D6_80).into(),
                    rgba(0x1B_1A_17_26).into(),
                    rgba(0x1B_1A_17_40).into(),
                )
            } else {
                (
                    surface.blend(elevated.opacity(0.65)),
                    bg,
                    bg.blend(surface.opacity(0.55)),
                    border.blend(fg.opacity(0.10)),
                    accent.opacity(0.50),
                    fg.opacity(0.18),
                    rgba(0x1B_1A_17_40).into(),
                )
            }
        };

    let mut colors = if is_dark {
        *ThemeColor::dark()
    } else {
        *ThemeColor::light()
    };

    colors.background = bg;
    colors.foreground = fg;
    colors.border = border;
    colors.input = input_border;
    colors.ring = ring;
    colors.selection = selection;
    colors.caret = accent;

    colors.sidebar = surface;
    colors.sidebar_foreground = fg;
    colors.sidebar_border = border_subtle;
    colors.sidebar_accent = sidebar_hover;
    colors.sidebar_accent_foreground = fg;
    colors.sidebar_primary = accent;
    colors.sidebar_primary_foreground = accent_fg;

    colors.title_bar = surface;
    colors.title_bar_border = border;
    colors.status_bar = surface;
    colors.status_bar_border = border;

    colors.popover = popover_bg;
    colors.popover_foreground = fg;
    colors.muted = muted_bg;
    colors.muted_foreground = muted_fg;

    colors.secondary = elevated;
    colors.secondary_foreground = fg;
    colors.secondary_hover = sidebar_hover;
    colors.secondary_active = elevated;

    colors.accent = sidebar_hover;
    colors.accent_foreground = fg;

    colors.primary = accent;
    colors.primary_foreground = accent_fg;
    colors.primary_hover = accent_hover;
    colors.primary_active = accent;

    colors.button = elevated;
    colors.button_foreground = fg;
    colors.button_hover = sidebar_hover;
    colors.button_active = elevated;
    colors.button_primary = accent;
    colors.button_primary_foreground = accent_fg;
    colors.button_primary_hover = accent_hover;
    colors.button_primary_active = accent;
    colors.button_secondary = elevated;
    colors.button_secondary_foreground = fg;
    colors.button_secondary_hover = sidebar_hover;
    colors.button_secondary_active = elevated;

    colors.link = accent_hover;
    colors.link_hover = accent;
    colors.link_active = accent;

    colors.list = bg;
    colors.list_head = surface;
    colors.list_even = muted_bg;
    colors.list_hover = sidebar_hover;
    colors.list_active = selection;
    colors.list_active_border = accent;
    colors.list_highlight_foreground = accent_hover;

    colors.table = bg;
    colors.table_head = muted_bg;
    colors.table_head_foreground = fg;
    colors.table_even = bg;
    colors.table_hover = sidebar_hover;
    colors.table_row_border = border_subtle;

    colors.tab_bar = elevated;
    colors.tab_bar_segmented = elevated;
    colors.tab = hsla(0., 0., 0., 0.);
    colors.tab_active = bg;
    colors.tab_foreground = muted_fg;
    colors.tab_active_foreground = fg;

    colors.success = success;
    colors.success_foreground = core_rgba_to_hsla(contrasting_accent_foreground(
        tokens.success,
        tokens.background,
    ));
    colors.warning = warning;
    colors.warning_foreground = core_rgba_to_hsla(contrasting_accent_foreground(
        tokens.warning,
        tokens.background,
    ));
    colors.danger = danger;
    colors.danger_foreground = core_rgba_to_hsla(contrasting_accent_foreground(
        tokens.error,
        tokens.background,
    ));
    colors.info = info;
    colors.info_foreground =
        core_rgba_to_hsla(contrasting_accent_foreground(info_rgba, tokens.background));

    colors.slider_bar = accent;
    colors.slider_thumb = if is_dark {
        rgb(0xE8_E9_ED).into()
    } else {
        rgb(0xFF_FF_FF).into()
    };
    colors.switch = if is_dark {
        rgb(0x2C_2F_37).into()
    } else {
        rgb(0xD9_D9_D4).into()
    };
    colors.switch_thumb = rgb(0xFF_FF_FF).into();
    colors.progress_bar = accent;

    colors.scrollbar = hsla(0., 0., 0., 0.);
    colors.scrollbar_thumb = scrollbar_thumb;
    colors.scrollbar_thumb_hover = muted_fg.opacity(0.45);
    colors.overlay = overlay;
    colors.group_box = muted_bg;
    colors.group_box_foreground = fg;

    let highlight_theme = build_highlight_theme(tokens, mode);
    let sans_font = SharedString::from(tokens.typography.sans_font.clone());
    let mono_font = SharedString::from(tokens.typography.mono_font.clone());
    let clamped_scale = if ui_font_scale.is_finite() {
        ui_font_scale.clamp(0.85, 1.40)
    } else {
        1.0
    };
    let base_prose = if prose_size_px.is_finite() {
        prose_size_px.clamp(12.0, 20.0)
    } else {
        14.0
    };
    let base_code = if code_size_px.is_finite() {
        code_size_px.clamp(11.0, 18.0)
    } else {
        13.0
    };
    let font_size = px((base_prose * clamped_scale).clamp(11.0, 28.0));
    let mono_size = px((base_code * clamped_scale).clamp(10.0, 25.0));

    Theme::update(cx, |theme| {
        theme.colors = colors;
        theme.font_family = sans_font;
        theme.mono_font_family = mono_font;
        theme.font_size = font_size;
        theme.mono_font_size = mono_size;
        theme.radius = px(6.);
        theme.radius_lg = px(8.);
        theme.shadow = !is_dark;
        if let Some(hl) = highlight_theme {
            theme.highlight_theme = hl;
        }
    });

    let derived = DerivedTextColors::derive(DerivedTextInputs::from_theme(cx.theme()));
    cx.set_global(derived);
}

/// Parses a Zed theme JSON document and live-applies its first variant to GPUI's [`Theme`].
pub fn apply_zed_theme_json(json: &str, cx: &mut App) -> CoreResult<Vec<ShaleThemeTokens>> {
    let imported = import_zed_theme_json(json)?;
    if let Some(first) = imported.first() {
        apply_shale_theme(first, cx);
    }
    Ok(imported)
}

fn build_highlight_theme(
    tokens: &ShaleThemeTokens,
    mode: ThemeMode,
) -> Option<Arc<HighlightTheme>> {
    let s = &tokens.syntax;
    let style_val = json!({
        "editor.background": tokens.surface.to_hex(),
        "editor.foreground": tokens.text.to_hex(),
        "syntax": {
            "keyword": { "color": s.keyword.to_hex() },
            "string": { "color": s.string.to_hex() },
            "comment": { "color": s.comment.to_hex(), "font_style": "italic" },
            "comment.doc": { "color": s.comment.to_hex(), "font_style": "italic" },
            "function": { "color": s.function.to_hex() },
            "type": { "color": s.type_name.to_hex() },
            "constructor": { "color": s.type_name.to_hex() },
            "number": { "color": s.number.to_hex() },
            "boolean": { "color": s.number.to_hex() },
            "operator": { "color": s.operator.to_hex() },
            "constant": { "color": s.constant.to_hex() },
            "variable": { "color": s.variable.to_hex() },
            "variable.special": { "color": s.keyword.to_hex() },
            "property": { "color": s.variable.to_hex() },
            "attribute": { "color": s.constant.to_hex() },
            "punctuation": { "color": s.punctuation.to_hex() },
            "punctuation.bracket": { "color": s.punctuation.to_hex() },
            "punctuation.delimiter": { "color": s.punctuation.to_hex() },
            "tag": { "color": s.keyword.to_hex() },
            "title": { "color": s.function.to_hex(), "font_weight": 600 },
            "link_uri": { "color": tokens.text_accent.to_hex() },
            "link_text": { "color": tokens.text_accent.to_hex() }
        }
    });
    let style: HighlightThemeStyle = serde_json::from_value(style_val).ok()?;
    let mut hl = (*if mode.is_dark() {
        HighlightTheme::default_dark()
    } else {
        HighlightTheme::default_light()
    })
    .clone();
    hl.name = tokens.name.clone();
    hl.appearance = mode;
    hl.style = style;
    Some(Arc::new(hl))
}

/// Returns the semantic 6px provider dot color for a [`ProviderKind`].
#[must_use]
pub fn provider_dot_color(kind: ProviderKind, is_dark: bool) -> Hsla {
    match kind {
        ProviderKind::OpenAi => rgb(0x10_A3_7F).into(),
        ProviderKind::Anthropic => rgb(0xD9_77_57).into(),
        ProviderKind::Google => rgb(0x4C_8D_F6).into(),
        ProviderKind::OpenRouter => rgb(0x9B_7B_FF).into(),
        ProviderKind::Ollama => {
            if is_dark {
                rgb(0xE8_E9_ED).into()
            } else {
                rgb(0x1B_1A_17).into()
            }
        }
        ProviderKind::LmStudio => rgb(0x5A_B8_E8).into(),
        ProviderKind::OpenAiCompatible => rgb(0x8B_8F_9A).into(),
    }
}

/// Returns a short display initial for a provider badge glyph.
#[must_use]
pub const fn provider_short_badge(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenAi => "O",
        ProviderKind::Anthropic => "C",
        ProviderKind::Google => "G",
        ProviderKind::OpenRouter => "R",
        ProviderKind::Ollama => "L",
        ProviderKind::LmStudio => "M",
        ProviderKind::OpenAiCompatible => "A",
    }
}

/// Returns a platform-appropriate shortcut label (glyphs on macOS, text on Linux/Windows).
#[must_use]
pub fn platform_shortcut(mac: &'static str, non_mac: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else {
        non_mac
    }
}

/// Builds a text tooltip the way the GPUI `Tooltip` example does.
pub fn text_tooltip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |window, cx| gpui_kit::component::tooltip::Tooltip::new(text.clone()).build(window, cx)
}

/// Renders a crisp Shale keycap chip (`18px` height, `11px` medium tabular mono, nowrap).
#[must_use]
pub fn kbd_chip(label: impl Into<SharedString>, cx: &App) -> Div {
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    div()
        .flex()
        .items_center()
        .justify_center()
        .h(px(18.))
        .min_w(px(18.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(p.elevated)
        .border_1()
        .border_color(p.border)
        .border_b_2()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .font_family(mono)
        .font_features(tabular_mono_features())
        .text_color(p.muted_foreground)
        .whitespace_nowrap()
        .flex_shrink_0()
        .child(label.into())
}

/// Renders tabular mono telemetry text with slashed zeros (`tnum` + `zero`) and single-line guard.
#[must_use]
pub fn mono_telemetry(text: impl Into<SharedString>, cx: &App) -> Div {
    let mono = cx.theme().mono_font_family.clone();
    div()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .font_family(mono)
        .font_features(tabular_mono_features())
        .whitespace_nowrap()
        .flex_shrink_0()
        .child(text.into())
}

/// Renders a 6px circular provider color dot.
#[must_use]
pub fn provider_dot(kind: ProviderKind, cx: &App) -> Div {
    let color = provider_dot_color(kind, cx.theme().is_dark());
    div()
        .w(px(6.))
        .h(px(6.))
        .rounded_full()
        .bg(color)
        .flex_shrink_0()
}

/// Renders the Shale three-strata geometric mark (three offset horizontal slabs).
///
/// The top slab carries the Shale Indigo primary accent while the two lower slabs
/// sit in muted stone, matching the layered strata motif at any size (`14px`, `16px`, `40px`).
#[must_use]
pub fn shale_strata_mark(size_px: f32, primary: Hsla, muted: Hsla) -> Div {
    let slab_h = (size_px * 0.20).max(2.0);
    let gap = (size_px * 0.14).max(1.5);
    let w_top = size_px * 0.82;
    let w_mid = size_px * 0.88;
    let w_bot = size_px * 0.72;
    let radius = (slab_h * 0.45).max(1.0);

    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(gap))
        .flex_shrink_0()
        .child(
            div()
                .ml(px(size_px * 0.14))
                .w(px(w_top))
                .h(px(slab_h))
                .rounded(px(radius))
                .bg(primary),
        )
        .child(
            div()
                .ml(px(size_px * 0.04))
                .w(px(w_mid))
                .h(px(slab_h))
                .rounded(px(radius))
                .bg(muted),
        )
        .child(
            div()
                .ml(px(size_px * 0.10))
                .w(px(w_bot))
                .h(px(slab_h))
                .rounded(px(radius))
                .bg(muted.opacity(0.65)),
        )
}

/// Formats a token count with comma separators (e.g. `12,480`).
#[must_use]
pub fn format_number(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        let remaining = s.len() - i;
        if i > 0 && remaining.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats USD currency concisely (`$4.82`, `$0.0041`, `$0.00`).
#[must_use]
pub fn format_usd(cost: f64) -> String {
    if cost == 0.0 {
        "$0.00".into()
    } else if cost < 0.01 {
        format!("${cost:.4}")
    } else {
        format!("${cost:.2}")
    }
}

/// Formats byte sizes concisely (`14.2 KB`, `2.1 MB`).
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_all_themes_meet_wcag_aa_across_core_surfaces() {
        const WCAG_AA: f64 = 4.5;

        let themes = builtin_all_themes();
        assert_eq!(themes.len(), 8);

        for theme in &themes {
            let surfaces = [
                ("background", theme.background),
                ("surface", theme.surface),
                ("elevated_surface", theme.elevated_surface),
            ];
            let foregrounds = [
                ("text", theme.text),
                ("text_muted", theme.text_muted),
                ("text_accent", theme.text_accent),
                ("accent", theme.accent),
                ("success", theme.success),
                ("warning", theme.warning),
                ("error", theme.error),
                ("syntax.keyword", theme.syntax.keyword),
                ("syntax.string", theme.syntax.string),
                ("syntax.comment", theme.syntax.comment),
                ("syntax.function", theme.syntax.function),
                ("syntax.type_name", theme.syntax.type_name),
                ("syntax.number", theme.syntax.number),
                ("syntax.operator", theme.syntax.operator),
                ("syntax.constant", theme.syntax.constant),
                ("syntax.variable", theme.syntax.variable),
                ("syntax.punctuation", theme.syntax.punctuation),
            ];

            for (fg_name, fg) in foregrounds {
                for (bg_name, bg) in surfaces {
                    let ratio = fg.contrast_ratio_over(bg);
                    assert!(
                        ratio >= WCAG_AA,
                        "{}: {fg_name} ({fg}) on {bg_name} ({bg}) = {ratio:.2}:1 < {WCAG_AA:.1}:1",
                        theme.name
                    );
                }
            }
        }
    }

    #[test]
    fn derive_wcag_aa_tertiary_preserves_contrast_even_for_tight_custom_palettes() {
        let bg = core_rgba_to_hsla(RgbaColor::rgb(0x1E, 0x1E, 0x2E));
        let surface = core_rgba_to_hsla(RgbaColor::rgb(0x18, 0x18, 0x25));
        let elevated = core_rgba_to_hsla(RgbaColor::rgb(0x31, 0x32, 0x44));
        let fg = core_rgba_to_hsla(RgbaColor::rgb(0xCD, 0xD6, 0xF4));
        // Deliberately under-contrasted muted color (~3.0:1 on elevated) as from a Zed theme.
        let weak_muted = core_rgba_to_hsla(RgbaColor::rgb(0x75, 0x7A, 0x90));

        let surfaces = [bg, surface, elevated];
        let tertiary = derive_wcag_aa_tertiary(bg, weak_muted, fg, &surfaces, true);
        for surface in surfaces {
            let ratio = hsla_contrast_ratio_over(tertiary, surface);
            assert!(
                ratio >= 4.5,
                "derived tertiary must meet WCAG AA on every surface, got {ratio:.2}:1"
            );
        }
    }

    #[gpui_kit::test]
    fn derived_text_colors_are_stored_once_per_theme(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::component::init(cx);

            for theme in builtin_all_themes() {
                apply_shale_theme(&theme, cx);
                let inputs = DerivedTextInputs::from_theme(cx.theme());
                let mut stored = *cx.global::<DerivedTextColors>();
                assert_eq!(stored.inputs, inputs, "{}: stale colors", theme.name);

                // A marker color shows that `from_app` reads the stored value, not a new search.
                let marker = hsla(0.5, 1.0, 0.5, 1.0);
                stored.tertiary = marker;
                stored.warning_on_tint = marker;
                cx.set_global(stored);
                let p = ShalePalette::from_app(cx);
                assert_eq!(p.tertiary, marker, "{}: tertiary", theme.name);
                assert_eq!(p.warning_on_tint, marker, "{}: warning", theme.name);
            }

            // A theme changed behind Shale's back must not get the stored colors.
            Theme::update(cx, |theme| theme.colors.background = rgb(0x20_20_20).into());
            let expected = DerivedTextColors::derive(DerivedTextInputs::from_theme(cx.theme()));
            let p = ShalePalette::from_app(cx);
            assert_eq!(p.tertiary, expected.tertiary);
            assert_eq!(p.warning_on_tint, expected.warning_on_tint);
        });
    }
}
