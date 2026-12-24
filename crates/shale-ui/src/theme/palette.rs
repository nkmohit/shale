//! The colors of the interface, taken from the active theme, and their contrast.

use gpui_kit::component::{ActiveTheme as _, Theme};
use gpui_kit::{App, BoxShadow, Hsla, Rgba, hsla, rgb, rgba};
use shale_core::RgbaColor;

use super::focus::{ShaleFocusRingConfig, focus_ring_shadow, popover_shadow};
use super::{shale_dark_tokens, shale_light_tokens};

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
    /// `primary` text for use on a tint of `primary` up to [`TEXT_TINT_MAX_OPACITY`], over any
    /// surface but `elevated`. Use [`ShalePalette::text_on_tint`] for other cases.
    pub primary_on_tint: Hsla,
    /// Same as `primary_on_tint`, for `success`.
    pub success_on_tint: Hsla,
    /// Same as `primary_on_tint`, for `danger`.
    pub danger_on_tint: Hsla,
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

/// Strongest tint that small text in the tint's own hue, such as `warning_on_tint`, is painted on.
pub const TEXT_TINT_MAX_OPACITY: f32 = 0.14;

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

/// Theme colors that the derived text colors depend on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct DerivedTextInputs {
    pub(super) is_dark: bool,
    pub(super) background: Hsla,
    pub(super) surface: Hsla,
    pub(super) elevated: Hsla,
    sidebar_hover: Hsla,
    pub(super) popover: Hsla,
    pub(super) muted: Hsla,
    pub(super) foreground: Hsla,
    pub(super) muted_foreground: Hsla,
    pub(super) primary: Hsla,
    pub(super) success: Hsla,
    pub(super) warning: Hsla,
    pub(super) danger: Hsla,
}

impl DerivedTextInputs {
    pub(super) fn from_theme(t: &Theme) -> Self {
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
            primary: t.primary,
            success: t.success,
            warning: t.warning,
            danger: t.danger,
        }
    }
}

/// Text colors found by a contrast search. [`ShalePalette::from_app`] runs for every rendered
/// row, so the search runs once when a theme is applied and the result is stored globally.
#[derive(Debug, Clone, Copy)]
pub(super) struct DerivedTextColors {
    pub(super) inputs: DerivedTextInputs,
    pub(super) tertiary: Hsla,
    pub(super) primary_on_tint: Hsla,
    pub(super) success_on_tint: Hsla,
    pub(super) warning_on_tint: Hsla,
    pub(super) danger_on_tint: Hsla,
}

impl gpui_kit::Global for DerivedTextColors {}

impl DerivedTextColors {
    pub(super) fn derive(inputs: DerivedTextInputs) -> Self {
        // Every opaque surface the views paint these tints over.
        let on_tint = |color: Hsla| {
            let tinted_surfaces = [
                inputs.background,
                inputs.surface,
                inputs.popover,
                inputs.muted,
            ]
            .map(|surface| surface.blend(color.opacity(TEXT_TINT_MAX_OPACITY)));
            strengthen_toward_foreground(color, inputs.foreground, &tinted_surfaces)
        };

        Self {
            inputs,
            tertiary: derive_theme_tertiary(&inputs),
            primary_on_tint: on_tint(inputs.primary),
            success_on_tint: on_tint(inputs.success),
            warning_on_tint: on_tint(inputs.warning),
            danger_on_tint: on_tint(inputs.danger),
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
    let (default_theme, default_tertiary) = if inputs.is_dark {
        (shale_dark_tokens(), rgb(0x83_88_96))
    } else {
        (shale_light_tokens(), rgb(0x65_64_5E))
    };
    // An imported theme can share the first two surfaces and still have a different third one.
    if approx_hsla_eq(
        inputs.background,
        core_rgba_to_hsla(default_theme.background),
    ) && approx_hsla_eq(inputs.surface, core_rgba_to_hsla(default_theme.surface))
        && approx_hsla_eq(
            inputs.elevated,
            core_rgba_to_hsla(default_theme.elevated_surface),
        )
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
            primary_on_tint: derived.primary_on_tint,
            success_on_tint: derived.success_on_tint,
            danger_on_tint: derived.danger_on_tint,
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

    /// Returns `color` strengthened only as far as text needs on a tint of itself with the given
    /// `opacity` over the opaque surface `base`. It searches for the color, so prefer the stored
    /// `*_on_tint` colors where they apply.
    #[must_use]
    pub fn text_on_tint(self, color: Hsla, opacity: f32, base: Hsla) -> Hsla {
        self.text_on(color, base.blend(color.opacity(opacity)))
    }

    /// Returns `color` strengthened only as far as text needs on `painted`, an opaque color.
    #[must_use]
    pub fn text_on(self, color: Hsla, painted: Hsla) -> Hsla {
        strengthen_toward_foreground(color, self.foreground, &[painted])
    }

    /// Returns a `warning` background tint. `warning_on_tint` text stays readable on it, so the
    /// opacity is capped at the strongest tint that color is derived for.
    #[must_use]
    pub fn warning_tint(self, opacity: f32) -> Hsla {
        self.warning.opacity(opacity.min(TEXT_TINT_MAX_OPACITY))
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
pub(super) fn derive_wcag_aa_tertiary(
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
/// `surfaces`. Returns `text` unchanged if it already passes.
///
/// The foreground of an imported theme can itself be too weak on a tint. Black or white, whichever
/// is stronger, takes its place then.
pub(super) fn strengthen_toward_foreground(
    text: Hsla,
    foreground: Hsla,
    surfaces: &[Hsla],
) -> Hsla {
    let passes =
        |candidate: Hsla| min_contrast_over(candidate, surfaces) >= DERIVED_TEXT_MIN_CONTRAST;
    if passes(text) {
        return text;
    }
    let foreground = if passes(foreground) {
        foreground
    } else {
        let (black, white) = (hsla(0., 0., 0., 1.), hsla(0., 0., 1., 1.));
        if min_contrast_over(black, surfaces) >= min_contrast_over(white, surfaces) {
            black
        } else {
            white
        }
    };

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
