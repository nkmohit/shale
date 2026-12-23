//! Shale theme tokens, GPUI `Theme` integration, 8 built-in themes, Zed live import, and micro-primitives.
//!
//! All colors follow the flat, hairline-driven Shale stone palette with WCAG AA contrast
//! (`>= 5.1:1` even on `tertiary` metadata), unified warm-stone Light ink, Indigo-tinted
//! popover shadows, focus rings, and tabular mono telemetry.

use std::sync::{Arc, LazyLock};

use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle};
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeColor, ThemeMode, box_shadow};
use gpui_kit::{
    AnyView, App, BoxShadow, Div, FontFeatures, FontId, FontWeight, Hsla, SharedString,
    Styled as _, TextSystem, Window, div, font, hsla, prelude::*, px, rgb, rgba,
};
use serde_json::json;
use shale_core::{
    CoreResult, ProviderKind, RgbaColor, ShaleThemeTokens, ThemeAppearance,
    builtin_community_themes, composite_over, contrasting_foreground, import_zed_theme_json,
};

static TABULAR_MONO_FEATURES: LazyLock<FontFeatures> =
    LazyLock::new(|| FontFeatures(Arc::new(vec![("tnum".into(), 1), ("zero".into(), 1)])));

/// Returns OpenType `tnum` + `zero` features for aligned tabular numerals with slashed zeros.
#[must_use]
pub fn tabular_mono_features() -> FontFeatures {
    TABULAR_MONO_FEATURES.clone()
}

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

impl ShalePalette {
    /// Derives the Shale palette from the active GPUI theme with WCAG AA `tertiary` contrast.
    #[must_use]
    pub fn from_app(cx: &App) -> Self {
        let t = cx.theme();
        let is_dark = t.is_dark();
        let default_dark_bg: Hsla = rgb(0x0F_10_13).into();
        let default_light_bg: Hsla = rgb(0xFF_FF_FF).into();

        // Explicit WCAG AA tertiary tokens:
        // Dark `#838896` (>= 5.18:1 on surface / 5.35:1 on bg),
        // Light `#65645E` (>= 5.51:1 on surface / 5.97:1 on bg).
        let tertiary = if is_dark {
            if approx_hsla_eq(t.background, default_dark_bg) {
                rgb(0x83_88_96).into()
            } else {
                t.background.blend(t.muted_foreground.opacity(0.84))
            }
        } else if approx_hsla_eq(t.background, default_light_bg) {
            rgb(0x65_64_5E).into()
        } else {
            t.background.blend(t.muted_foreground.opacity(0.86))
        };

        let (syntax_key, syntax_string, syntax_number, syntax_punct) = if is_dark {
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
                rgb(0xAE_53_17).into(),
                rgb(0x65_64_5E).into(),
            )
        };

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
            tertiary,
            primary: t.primary,
            primary_hover: t.primary_hover,
            primary_foreground: t.primary_foreground,
            ring: t.ring,
            selection: t.selection,
            success: t.success,
            warning: t.warning,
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

fn approx_hsla_eq(a: Hsla, b: Hsla) -> bool {
    (a.h - b.h).abs() < 0.01 && (a.s - b.s).abs() < 0.01 && (a.l - b.l).abs() < 0.01
}

/// Returns a zero-layout-shift 2px focus ring shadow tinted with the active accent,
/// automatically using high-visibility contrast when High-Contrast theme or
/// Always-Visible Focus Rings is enabled on `p`.
///
/// Only for elements with an opaque background, see [`focus_ring_shadow_for`].
#[must_use]
pub fn focus_ring_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    focus_ring_shadow_for(p, p.high_visibility_focus_ring)
}

/// Returns a zero-layout-shift 2px accent focus ring followed by a faint 2px outer glow.
///
/// The ring must reach 3:1 against the surface around it (WCAG 2.2 SC 1.4.11) because some
/// controls show no other focus indicator, so only the decorative glow uses a low alpha.
/// The ring is fully opaque when `high_visibility` is enabled (high-contrast themes or
/// Always-Visible Focus Rings).
///
/// Only use this on elements with an opaque background. GPUI paints a drop shadow as a filled
/// rectangle behind the element, not as an outline, so without an opaque background the accent
/// shows through behind the content. Other elements need [`focus_ring_inset_shadow`].
#[must_use]
pub fn focus_ring_shadow_for(p: ShalePalette, high_visibility: bool) -> Vec<BoxShadow> {
    let ring_alpha = if high_visibility { 1.0 } else { 0.90 };
    vec![
        box_shadow(0., 0., 0., 2., p.primary.opacity(ring_alpha)),
        box_shadow(0., 0., 0., 4., p.primary.opacity(0.35)),
    ]
}

/// Returns a zero-layout-shift solid 2px accent ring drawn just inside the element's edge.
///
/// GPUI leaves the middle of an inset shadow clear, so this ring never tints the content and is
/// safe on elements with no background or a translucent one. It covers a 1px border.
#[must_use]
pub fn focus_ring_inset_shadow(p: ShalePalette) -> Vec<BoxShadow> {
    vec![box_shadow(0., 0., 0., 2., p.primary).inset()]
}

/// Extension trait applying consistent `:focus-visible` and Always-Visible focus rings
/// across interactive Shale controls.
pub trait ShaleFocusRingExt: Sized {
    /// Applies an accent border and a 2px inset focus ring on `:focus-visible`, and also on
    /// `.focus(...)` (including pointer focus) when `p.always_visible_focus_rings` is enabled.
    /// Works with any background, including none.
    fn shale_focus_ring(self, p: ShalePalette) -> Self;

    /// Applies a 2px focus ring shadow (without overriding border color) on `:focus-visible`,
    /// and also on `.focus(...)` when `p.always_visible_focus_rings` is enabled.
    /// The element must have an opaque background, see [`focus_ring_shadow_for`].
    fn shale_focus_ring_shadow_only(self, p: ShalePalette) -> Self;
}

impl<E> ShaleFocusRingExt for E
where
    E: gpui_kit::StatefulInteractiveElement,
{
    fn shale_focus_ring(self, p: ShalePalette) -> Self {
        let el = self
            .focus_visible(move |s| s.border_color(p.primary).shadow(focus_ring_inset_shadow(p)));
        if p.always_visible_focus_rings {
            el.focus(move |s| s.border_color(p.primary).shadow(focus_ring_inset_shadow(p)))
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

/// Virtual GPUI family mapped to the native OS UI font (`.AppleSystemUIFont` on macOS,
/// `Segoe UI` on Windows, system sans fallback on Linux).
pub const SYSTEM_UI_FONT_FAMILY: &str = ".SystemUIFont";

/// Sentinel family name that is never installed on any host OS, used to discover
/// which [`FontId`] GPUI's fallback stack resolves missing font requests to.
const MISSING_FONT_PROBE: &str = "__shale_missing_font_probe__";

/// Prioritized monospace fallback families for macOS.
const MACOS_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Courier New",
    "Cascadia Mono",
    "Consolas",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
];

/// Prioritized monospace fallback families for Windows.
const WINDOWS_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "Courier New",
    "SF Mono",
    "Menlo",
    "Monaco",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
];

/// Prioritized monospace fallback families for Linux and other Unix platforms.
const LINUX_MONO_FALLBACKS: &[&str] = &[
    "JetBrains Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Ubuntu Mono",
    "FreeMono",
    "Courier 10 Pitch",
    "Courier New",
    "SF Mono",
    "Menlo",
    "Monaco",
    "Cascadia Mono",
    "Consolas",
];

/// Prioritized prose/UI fallback families for macOS.
///
/// `.SystemUIFont` resolves via GPUI to `.AppleSystemUIFont` (San Francisco),
/// keeping prose on the native macOS UI font instead of falling back to Helvetica.
const MACOS_SANS_FALLBACKS: &[&str] = &[
    "Inter",
    SYSTEM_UI_FONT_FAMILY,
    "SF Pro Text",
    "SF Pro",
    "Helvetica Neue",
    "Helvetica",
    "Arial",
];

/// Prioritized prose/UI fallback families for Windows.
const WINDOWS_SANS_FALLBACKS: &[&str] = &["Inter", SYSTEM_UI_FONT_FAMILY, "Segoe UI", "Arial"];

/// Prioritized prose/UI fallback families for Linux and other Unix platforms.
const LINUX_SANS_FALLBACKS: &[&str] = &[
    "Inter",
    "Adwaita Sans",
    "Ubuntu",
    "Cantarell",
    "Noto Sans",
    "Liberation Sans",
    "DejaVu Sans",
    SYSTEM_UI_FONT_FAMILY,
];

#[must_use]
const fn platform_mono_fallbacks() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        MACOS_MONO_FALLBACKS
    } else if cfg!(target_os = "windows") {
        WINDOWS_MONO_FALLBACKS
    } else {
        LINUX_MONO_FALLBACKS
    }
}

#[must_use]
const fn platform_sans_fallbacks() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        MACOS_SANS_FALLBACKS
    } else if cfg!(target_os = "windows") {
        WINDOWS_SANS_FALLBACKS
    } else {
        LINUX_SANS_FALLBACKS
    }
}

#[must_use]
const fn default_platform_mono_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

fn resolve_font_family_with(
    requested: &str,
    fallbacks: &[&str],
    mut is_installed: impl FnMut(&str) -> bool,
    last_resort: &str,
) -> SharedString {
    let trimmed = requested.trim();
    if !trimmed.is_empty() && is_installed(trimmed) {
        return SharedString::from(trimmed.to_owned());
    }
    for &candidate in fallbacks {
        if candidate == trimmed {
            continue;
        }
        if is_installed(candidate) {
            return SharedString::from(candidate);
        }
    }
    SharedString::from(last_resort.to_owned())
}

fn missing_font_resolution(text_system: &TextSystem) -> (FontId, Option<SharedString>) {
    let missing_id = text_system.resolve_font(&font(MISSING_FONT_PROBE));
    let missing_family = text_system
        .get_font_for_id(missing_id)
        .map(|resolved| resolved.family);
    (missing_id, missing_family)
}

fn is_font_installed_in_text_system(
    text_system: &TextSystem,
    family: &str,
    missing_id: FontId,
    missing_family: Option<&str>,
    allow_fallback_family_match: bool,
) -> bool {
    let resolved_id = text_system.resolve_font(&font(family.to_owned()));
    if resolved_id != missing_id {
        return true;
    }
    allow_fallback_family_match
        && missing_family
            .is_some_and(|fallback| fallback != MISSING_FONT_PROBE && fallback == family)
}

/// Resolves `requested` or the first installed family of `fallbacks` in `text_system`.
///
/// The fallback list is a parameter so that each platform's order can be tested on any host.
fn resolve_installed_font_family(
    text_system: &TextSystem,
    requested: &str,
    fallbacks: &[&str],
    allow_fallback_family_match: bool,
    last_resort: &str,
) -> SharedString {
    let (missing_id, missing_family) = missing_font_resolution(text_system);
    resolve_font_family_with(
        requested,
        fallbacks,
        |candidate| {
            is_font_installed_in_text_system(
                text_system,
                candidate,
                missing_id,
                missing_family.as_deref(),
                allow_fallback_family_match,
            )
        },
        last_resort,
    )
}

/// Resolves the preferred monospace font family against GPUI's active [`TextSystem`].
///
/// When `requested` (e.g. `"JetBrains Mono"`) is not installed on the host OS, GPUI's
/// default fallback stack would otherwise resolve it to a proportional font such as
/// `Helvetica` on macOS, breaking column alignment in code blocks, diffs, and telemetry.
/// This probes `requested` followed by a prioritized platform monospace fallback list
/// and returns the first installed fixed-width family.
#[must_use]
pub fn resolve_mono_font_family(requested: &str, cx: &App) -> SharedString {
    let text_system = cx.text_system();
    if cfg!(target_family = "wasm") && text_system.all_font_names().is_empty() {
        return SharedString::from(default_platform_mono_font());
    }
    let resolved = resolve_installed_font_family(
        text_system,
        requested,
        platform_mono_fallbacks(),
        false,
        default_platform_mono_font(),
    );
    if resolved.as_ref() != requested.trim() {
        tracing::debug!(
            requested = %requested,
            resolved = %resolved,
            "requested monospace font unavailable; using fixed-width fallback"
        );
    }
    resolved
}

/// Resolves the preferred prose/UI font family against GPUI's active [`TextSystem`].
///
/// When `requested` (e.g. `"Inter"`) is not installed on the host OS, this falls back
/// to the platform's native UI/prose font (`.SystemUIFont` / San Francisco on macOS,
/// Segoe UI on Windows, desktop sans on Linux) rather than leaving GPUI to fall through
/// to Helvetica.
#[must_use]
pub fn resolve_sans_font_family(requested: &str, cx: &App) -> SharedString {
    let text_system = cx.text_system();
    if cfg!(target_family = "wasm") && text_system.all_font_names().is_empty() {
        return SharedString::from(SYSTEM_UI_FONT_FAMILY);
    }
    let resolved = resolve_installed_font_family(
        text_system,
        requested,
        platform_sans_fallbacks(),
        true,
        SYSTEM_UI_FONT_FAMILY,
    );
    if resolved.as_ref() != requested.trim() {
        tracing::debug!(
            requested = %requested,
            resolved = %resolved,
            "requested prose font unavailable; using native UI fallback"
        );
    }
    resolved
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

/// Danger-variant button colors derived from a theme's `error` token.
struct DangerButtonColors {
    fill: RgbaColor,
    hover: RgbaColor,
    active: RgbaColor,
    label: RgbaColor,
}

impl DangerButtonColors {
    /// Tints the fills with `danger` (an opaque color) and keeps the label readable on them.
    ///
    /// A label in the raw `error` color loses contrast against a tint of itself, so it is mixed
    /// toward black or white in small steps, only as far as needed to reach WCAG AA (AAA in
    /// high-contrast themes) in every button state on every base surface.
    fn derive(tokens: &ShaleThemeTokens, danger: RgbaColor) -> Self {
        const MIX_STEPS: u8 = 20;

        let tint = |alpha: u8| RgbaColor::rgba(danger.r, danger.g, danger.b, alpha);
        // About 12%, 18% and 26% opacity.
        let (fill, hover, active) = (tint(0x1F), tint(0x2E), tint(0x42));

        let target = if is_high_contrast_theme_name(&tokens.name) {
            7.0
        } else {
            4.5
        };
        let backdrops: Vec<RgbaColor> =
            [tokens.background, tokens.surface, tokens.elevated_surface]
                .into_iter()
                .flat_map(|surface| {
                    let base = composite_over(surface, tokens.background);
                    [fill, hover, active].map(|state| composite_over(state, base))
                })
                .collect();
        let worst_contrast = |color: RgbaColor| {
            backdrops
                .iter()
                .map(|backdrop| color.contrast_ratio(*backdrop))
                .fold(f64::INFINITY, f64::min)
        };

        let black = RgbaColor::rgb(0x00, 0x00, 0x00);
        let white = RgbaColor::rgb(0xFF, 0xFF, 0xFF);
        let pole = if worst_contrast(white) >= worst_contrast(black) {
            white
        } else {
            black
        };
        let label = (0..=MIX_STEPS)
            .map(|step| {
                let alpha = (u16::from(step) * 255 / u16::from(MIX_STEPS)) as u8;
                composite_over(RgbaColor::rgba(pole.r, pole.g, pole.b, alpha), danger)
            })
            .find(|candidate| worst_contrast(*candidate) >= target)
            .unwrap_or(pole);

        Self {
            fill,
            hover,
            active,
            label,
        }
    }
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

    Theme::change(mode, None, cx);
    set_high_contrast_theme_global(is_high_contrast_theme_name(&tokens.name), cx);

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
    // Imported themes may use a translucent `error`; flatten it so tints and ink are predictable.
    let danger_rgba = composite_over(tokens.error, tokens.background);
    let danger = core_rgba_to_hsla(danger_rgba);
    let danger_fg = core_rgba_to_hsla(contrasting_foreground(danger_rgba, tokens.background));
    let danger_button = DangerButtonColors::derive(tokens, danger_rgba);
    let info: Hsla = if is_dark {
        rgb(0x5A_B8_E8).into()
    } else {
        rgb(0x2B_7F_B8).into()
    };

    let (sidebar_hover, popover_bg, muted_bg, input_border, ring, scrollbar_thumb, overlay) =
        if is_dark {
            let is_default_dark = tokens.background == RgbaColor::rgb(0x0F, 0x10, 0x13);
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
            let is_default_light = tokens.background == RgbaColor::rgb(0xFF, 0xFF, 0xFF);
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
    colors.button_danger = core_rgba_to_hsla(danger_button.fill);
    colors.button_danger_foreground = core_rgba_to_hsla(danger_button.label);
    colors.button_danger_hover = core_rgba_to_hsla(danger_button.hover);
    colors.button_danger_active = core_rgba_to_hsla(danger_button.active);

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
    colors.success_foreground = accent_fg;
    colors.warning = warning;
    colors.warning_foreground = accent_fg;
    colors.danger = danger;
    colors.danger_foreground = danger_fg;
    // gpui-kit pairs these with `danger_foreground` too, so they must follow the theme as well.
    colors.danger_hover = bg.blend(danger.opacity(0.9));
    colors.danger_active = danger;
    colors.info = info;
    colors.info_foreground = accent_fg;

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
    let sans_font = resolve_sans_font_family(&tokens.typography.sans_font, cx);
    let mono_font = resolve_mono_font_family(&tokens.typography.mono_font, cx);
    let resolved_mono_font = mono_font.clone();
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

    // `gpui-kit`'s `Theme::update` runs its own default-mono probe whenever
    // `mono_font_family` equals the crate's platform default (`Menlo` / `Consolas` /
    // `DejaVu Sans Mono`), backed by a process-global `OnceLock`. Keep Shale's
    // per-`TextSystem` resolution authoritative across both `Theme` and Base tokens.
    if cx.theme().mono_font_family != resolved_mono_font {
        Theme::global_mut(cx).mono_font_family = resolved_mono_font;
        Theme::sync_base(cx);
        cx.refresh_windows();
    }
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
    use std::borrow::Cow;
    use std::io::{Error as IoError, ErrorKind};
    use std::sync::Arc;

    use gpui_kit::{
        Bounds, DevicePixels, Font, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem,
        Pixels, PlatformTextSystem, RenderGlyphParams, Result as GpuiResult, Size, TestAppContext,
        TestDispatcher, TextRenderingMode, size,
    };

    use super::*;

    fn among<'a>(installed: &'a [&'a str]) -> impl FnMut(&str) -> bool + 'a {
        move |candidate| installed.contains(&candidate)
    }

    #[test]
    fn mono_fallback_prefers_requested_jetbrains_mono_when_installed() {
        for (fallbacks, last_resort) in [
            (MACOS_MONO_FALLBACKS, "Menlo"),
            (WINDOWS_MONO_FALLBACKS, "Consolas"),
            (LINUX_MONO_FALLBACKS, "DejaVu Sans Mono"),
        ] {
            let installed = [
                "Helvetica",
                "JetBrains Mono",
                "Menlo",
                "Consolas",
                "DejaVu Sans Mono",
            ];
            let resolved = resolve_font_family_with(
                "JetBrains Mono",
                fallbacks,
                among(&installed),
                last_resort,
            );
            assert_eq!(resolved.as_ref(), "JetBrains Mono");
        }
    }

    #[test]
    fn mono_fallback_macos_resolves_fixed_width_when_jetbrains_mono_absent() {
        let with_sf_mono = ["Helvetica", "SF Mono", "Menlo", "Monaco", "Courier New"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                MACOS_MONO_FALLBACKS,
                among(&with_sf_mono),
                "Menlo",
            )
            .as_ref(),
            "SF Mono"
        );

        let stock_macos = [
            "Helvetica",
            "Helvetica Neue",
            "Menlo",
            "Monaco",
            "Courier New",
        ];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                MACOS_MONO_FALLBACKS,
                among(&stock_macos),
                "Menlo",
            )
            .as_ref(),
            "Menlo"
        );

        let without_menlo = ["Helvetica", "Monaco", "Courier New"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                MACOS_MONO_FALLBACKS,
                among(&without_menlo),
                "Menlo",
            )
            .as_ref(),
            "Monaco"
        );

        let courier_only = ["Helvetica", "Courier New"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                MACOS_MONO_FALLBACKS,
                among(&courier_only),
                "Menlo",
            )
            .as_ref(),
            "Courier New"
        );
    }

    #[test]
    fn mono_fallback_windows_and_linux_orders() {
        let win_modern = ["Segoe UI", "Cascadia Mono", "Consolas", "Courier New"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                WINDOWS_MONO_FALLBACKS,
                among(&win_modern),
                "Consolas",
            )
            .as_ref(),
            "Cascadia Mono"
        );

        let win_legacy = ["Segoe UI", "Consolas", "Courier New"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                WINDOWS_MONO_FALLBACKS,
                among(&win_legacy),
                "Consolas",
            )
            .as_ref(),
            "Consolas"
        );

        let linux_dejavu = ["DejaVu Sans", "DejaVu Sans Mono", "Liberation Mono"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                LINUX_MONO_FALLBACKS,
                among(&linux_dejavu),
                "DejaVu Sans Mono",
            )
            .as_ref(),
            "DejaVu Sans Mono"
        );

        let linux_liberation = ["Ubuntu", "Liberation Mono", "Ubuntu Mono"];
        assert_eq!(
            resolve_font_family_with(
                "JetBrains Mono",
                LINUX_MONO_FALLBACKS,
                among(&linux_liberation),
                "DejaVu Sans Mono",
            )
            .as_ref(),
            "Liberation Mono"
        );
    }

    #[test]
    fn mono_fallback_honors_custom_installed_font_and_blank_requests() {
        let installed = ["Helvetica", "Fira Code", "Menlo"];
        assert_eq!(
            resolve_font_family_with(
                "Fira Code",
                MACOS_MONO_FALLBACKS,
                among(&installed),
                "Menlo"
            )
            .as_ref(),
            "Fira Code"
        );
        assert_eq!(
            resolve_font_family_with("   ", MACOS_MONO_FALLBACKS, among(&installed), "Menlo")
                .as_ref(),
            "Menlo"
        );
    }

    #[test]
    fn sans_fallback_keeps_inter_or_falls_back_to_native_ui_font() {
        let mac_without_inter = ["Helvetica", SYSTEM_UI_FONT_FAMILY, "Menlo"];
        assert_eq!(
            resolve_font_family_with(
                "Inter",
                MACOS_SANS_FALLBACKS,
                among(&mac_without_inter),
                SYSTEM_UI_FONT_FAMILY,
            )
            .as_ref(),
            SYSTEM_UI_FONT_FAMILY
        );

        let mac_with_inter = ["Helvetica", "Inter", SYSTEM_UI_FONT_FAMILY, "Menlo"];
        assert_eq!(
            resolve_font_family_with(
                "Inter",
                MACOS_SANS_FALLBACKS,
                among(&mac_with_inter),
                SYSTEM_UI_FONT_FAMILY,
            )
            .as_ref(),
            "Inter"
        );

        let linux_without_inter = ["DejaVu Sans", "Liberation Sans", "DejaVu Sans Mono"];
        assert_eq!(
            resolve_font_family_with(
                "Inter",
                LINUX_SANS_FALLBACKS,
                among(&linux_without_inter),
                SYSTEM_UI_FONT_FAMILY,
            )
            .as_ref(),
            "Liberation Sans"
        );
    }

    /// Synthetic [`PlatformTextSystem`] simulating a host OS with an explicit list
    /// of installed font families, fixed-width metrics for monospace families, and
    /// proportional metrics for prose families.
    struct MockFontTextSystem {
        families: Vec<(&'static str, bool)>,
    }

    impl MockFontTextSystem {
        fn new(families: Vec<(&'static str, bool)>) -> Self {
            Self { families }
        }

        fn is_mono(&self, font_id: FontId) -> bool {
            self.families
                .get(font_id.0.saturating_sub(1))
                .is_some_and(|(_, mono)| *mono)
        }
    }

    impl PlatformTextSystem for MockFontTextSystem {
        fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> GpuiResult<()> {
            Ok(())
        }

        fn all_font_names(&self) -> Vec<String> {
            self.families
                .iter()
                .filter(|(name, _)| !name.starts_with('.'))
                .map(|(name, _)| (*name).to_owned())
                .collect()
        }

        fn font_id(&self, descriptor: &Font) -> GpuiResult<FontId> {
            self.families
                .iter()
                .position(|(name, _)| *name == descriptor.family.as_ref())
                .map(|idx| FontId(idx + 1))
                .ok_or_else(|| {
                    IoError::new(
                        ErrorKind::NotFound,
                        format!("font not installed: {}", descriptor.family),
                    )
                    .into()
                })
        }

        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            NoopTextSystem.font_metrics(font_id)
        }

        fn typographic_bounds(
            &self,
            font_id: FontId,
            glyph_id: GlyphId,
        ) -> GpuiResult<Bounds<f32>> {
            NoopTextSystem.typographic_bounds(font_id, glyph_id)
        }

        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Size<f32>> {
            if self.is_mono(font_id) {
                Ok(size(602.0, 0.0))
            } else {
                let width = match char::from_u32(glyph_id.0) {
                    Some('i') => 222.0,
                    Some('W') => 944.0,
                    Some('0') => 556.0,
                    Some(' ') => 278.0,
                    _ => 520.0,
                };
                Ok(size(width, 0.0))
            }
        }

        fn glyph_for_char(&self, _font_id: FontId, ch: char) -> Option<GlyphId> {
            Some(GlyphId(ch as u32))
        }

        fn glyph_raster_bounds(
            &self,
            params: &RenderGlyphParams,
        ) -> GpuiResult<Bounds<DevicePixels>> {
            NoopTextSystem.glyph_raster_bounds(params)
        }

        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> GpuiResult<(Size<DevicePixels>, Vec<u8>)> {
            NoopTextSystem.rasterize_glyph(params, raster_bounds)
        }

        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            NoopTextSystem.layout_line(text, font_size, runs)
        }

        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            NoopTextSystem.recommended_rendering_mode(font_id, font_size)
        }
    }

    fn assert_fixed_width_advances(text_system: &TextSystem, family: &str) {
        let font_id = text_system.resolve_font(&font(family.to_owned()));
        let font_size = px(14.0);
        let advances: Vec<f32> = ['i', 'W', '0', ' ']
            .into_iter()
            .map(|ch| {
                f32::from(
                    text_system
                        .advance(font_id, font_size, ch)
                        .expect("glyph advance")
                        .width,
                )
            })
            .collect();
        let baseline = advances[0];
        assert!(baseline > 0.0, "expected positive advance for {family}");
        for (ch, adv) in ['i', 'W', '0', ' '].into_iter().zip(advances) {
            assert!(
                (adv - baseline).abs() < 0.05,
                "expected fixed-width advance for {family:?} char {ch:?}: got {adv}px vs 'i'={baseline}px"
            );
        }
    }

    fn assert_proportional_advances(text_system: &TextSystem, family: &str) {
        let font_id = text_system.resolve_font(&font(family.to_owned()));
        let font_size = px(14.0);
        let i_adv = f32::from(
            text_system
                .advance(font_id, font_size, 'i')
                .expect("i advance")
                .width,
        );
        let w_adv = f32::from(
            text_system
                .advance(font_id, font_size, 'W')
                .expect("W advance")
                .width,
        );
        assert!(
            i_adv < w_adv,
            "expected proportional prose font {family:?} to have 'i' ({i_adv}px) < 'W' ({w_adv}px)"
        );
    }

    #[test]
    fn gpui_theme_falls_back_to_installed_monospace_and_separate_prose_when_preferred_absent() {
        let mock = Arc::new(MockFontTextSystem::new(vec![
            ("Helvetica", false),
            (SYSTEM_UI_FONT_FAMILY, false),
            ("Menlo", true),
            ("Monaco", true),
        ]));
        let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_shale_dark(cx);

            assert_eq!(cx.theme().mono_font_family.as_ref(), "Menlo");
            assert_eq!(
                gpui_kit::base::Theme::global(cx)
                    .tokens
                    .typography
                    .mono
                    .as_ref(),
                "Menlo"
            );
            assert_ne!(cx.theme().mono_font_family.as_ref(), "Helvetica");
            assert_eq!(cx.theme().font_family.as_ref(), SYSTEM_UI_FONT_FAMILY);
            assert_eq!(
                gpui_kit::base::Theme::global(cx)
                    .tokens
                    .typography
                    .sans
                    .as_ref(),
                SYSTEM_UI_FONT_FAMILY
            );

            assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
            assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
        });
    }

    #[test]
    fn gpui_theme_preserves_jetbrains_mono_and_inter_when_installed() {
        let mock = Arc::new(MockFontTextSystem::new(vec![
            ("Helvetica", false),
            (SYSTEM_UI_FONT_FAMILY, false),
            ("Inter", false),
            ("JetBrains Mono", true),
            ("Menlo", true),
        ]));
        let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_shale_dark(cx);

            assert_eq!(cx.theme().mono_font_family.as_ref(), "JetBrains Mono");
            assert_eq!(
                gpui_kit::base::Theme::global(cx)
                    .tokens
                    .typography
                    .mono
                    .as_ref(),
                "JetBrains Mono"
            );
            assert_eq!(cx.theme().font_family.as_ref(), "Inter");
            assert_eq!(
                gpui_kit::base::Theme::global(cx)
                    .tokens
                    .typography
                    .sans
                    .as_ref(),
                "Inter"
            );

            assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
            assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
        });
    }

    #[test]
    fn gpui_theme_handles_fallback_stack_prose_collision_on_minimal_linux_font_set() {
        let mock = Arc::new(MockFontTextSystem::new(vec![
            ("DejaVu Sans", false),
            ("DejaVu Sans Mono", true),
        ]));
        let cx = TestAppContext::build_with_text_system(TestDispatcher::new(0), None, mock);
        cx.update(|cx| {
            gpui_kit::init(cx);
            apply_shale_dark(cx);

            assert_eq!(cx.theme().mono_font_family.as_ref(), "DejaVu Sans Mono");
            assert_eq!(
                gpui_kit::base::Theme::global(cx)
                    .tokens
                    .typography
                    .mono
                    .as_ref(),
                "DejaVu Sans Mono"
            );
            assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());

            // The theme uses the host's prose list, and only the Linux one names DejaVu Sans,
            // so pass that list in explicitly to cover the collision on every OS.
            let prose = resolve_installed_font_family(
                cx.text_system(),
                "Inter",
                LINUX_SANS_FALLBACKS,
                true,
                SYSTEM_UI_FONT_FAMILY,
            );
            assert_eq!(prose.as_ref(), "DejaVu Sans");
            assert_proportional_advances(cx.text_system(), prose.as_ref());
            if cfg!(target_os = "linux") {
                assert_eq!(cx.theme().font_family, prose);
            }
        });
    }

    #[cfg(target_os = "linux")]
    struct FilteringTextSystem {
        inner: Arc<dyn PlatformTextSystem>,
        blocked: &'static [&'static str],
    }

    #[cfg(target_os = "linux")]
    impl PlatformTextSystem for FilteringTextSystem {
        fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> GpuiResult<()> {
            self.inner.add_fonts(fonts)
        }

        fn all_font_names(&self) -> Vec<String> {
            self.inner
                .all_font_names()
                .into_iter()
                .filter(|name| !self.blocked.contains(&name.as_str()))
                .collect()
        }

        fn font_id(&self, descriptor: &Font) -> GpuiResult<FontId> {
            if self.blocked.contains(&descriptor.family.as_ref()) {
                return Err(IoError::new(
                    ErrorKind::NotFound,
                    format!("blocked font: {}", descriptor.family),
                )
                .into());
            }
            self.inner.font_id(descriptor)
        }

        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            self.inner.font_metrics(font_id)
        }

        fn typographic_bounds(
            &self,
            font_id: FontId,
            glyph_id: GlyphId,
        ) -> GpuiResult<Bounds<f32>> {
            self.inner.typographic_bounds(font_id, glyph_id)
        }

        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> GpuiResult<Size<f32>> {
            self.inner.advance(font_id, glyph_id)
        }

        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            self.inner.glyph_for_char(font_id, ch)
        }

        fn glyph_raster_bounds(
            &self,
            params: &RenderGlyphParams,
        ) -> GpuiResult<Bounds<DevicePixels>> {
            self.inner.glyph_raster_bounds(params)
        }

        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> GpuiResult<(Size<DevicePixels>, Vec<u8>)> {
            self.inner.rasterize_glyph(params, raster_bounds)
        }

        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            self.inner.layout_line(text, font_size, runs)
        }

        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            self.inner.recommended_rendering_mode(font_id, font_size)
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_platform_text_system_has_equal_mono_advances_with_and_without_preferred_fonts() {
        let real_ts = gpui_kit::platform::current_platform(true).text_system();

        // 1. Unfiltered host fonts (with preferred fonts if installed on the host).
        let cx_present = TestAppContext::build_with_text_system(
            TestDispatcher::new(0),
            None,
            Arc::clone(&real_ts),
        );
        cx_present.update(|cx| {
            gpui_kit::init(cx);
            apply_shale_dark(cx);
            assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
            assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
            assert_ne!(cx.theme().mono_font_family, cx.theme().font_family);
        });

        // 2. Host text system with JetBrains Mono and Inter explicitly hidden.
        let filtered_ts = Arc::new(FilteringTextSystem {
            inner: real_ts,
            blocked: &["JetBrains Mono", "Inter"],
        });
        let cx_absent =
            TestAppContext::build_with_text_system(TestDispatcher::new(0), None, filtered_ts);
        cx_absent.update(|cx| {
            gpui_kit::init(cx);
            apply_shale_dark(cx);
            assert_ne!(cx.theme().mono_font_family.as_ref(), "JetBrains Mono");
            assert_ne!(cx.theme().font_family.as_ref(), "Inter");
            assert_ne!(cx.theme().mono_font_family, cx.theme().font_family);
            assert_eq!(
                gpui_kit::base::Theme::global(cx).tokens.typography.mono,
                cx.theme().mono_font_family
            );
            assert_fixed_width_advances(cx.text_system(), cx.theme().mono_font_family.as_ref());
            assert_proportional_advances(cx.text_system(), cx.theme().font_family.as_ref());
        });
    }
}
