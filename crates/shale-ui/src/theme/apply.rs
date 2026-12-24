//! Applies a Shale theme, its fonts and its highlighting to GPUI.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle};
use gpui_kit::component::input::CursorBlink;
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeColor, ThemeMode};
use gpui_kit::{App, Global, Window, WindowId, hsla, px, rgb, rgba};
use serde_json::json;
use shale_core::{
    CoreResult, RgbaColor, ShaleThemeTokens, ThemeAppearance, contrasting_accent_foreground,
    import_zed_theme_json,
};

use super::focus::set_high_contrast_theme_global;
use super::fonts::{resolve_mono_font_family, resolve_sans_font_family};
use super::palette::{
    DerivedTextColors, DerivedTextInputs, core_rgba_to_hsla, hsla_to_core_rgba,
    strengthen_toward_foreground,
};
use super::zoom::{BASE_UI_FONT_SIZE_PX, UiFontScale, clamp_ui_font_scale};
use super::{is_high_contrast_theme_name, shale_dark_tokens, shale_light_tokens};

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
    apply_typography_settings(BASE_UI_FONT_SIZE_PX, 13.0, scale, cx);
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
                    let base = surface.composite_over(tokens.background);
                    [fill, hover, active].map(|state| state.composite_over(base))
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
                RgbaColor::rgba(pole.r, pole.g, pole.b, alpha).composite_over(danger)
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct AppliedShaleTheme {
    pub(super) name: String,
    pub(super) is_dark: bool,
    ui_font_scale_bits: u32,
    prose_size_bits: u32,
    code_size_bits: u32,
}

impl gpui_kit::Global for AppliedShaleTheme {}

fn normalize_typography_triple(
    ui_font_scale: f32,
    prose_size_px: f32,
    code_size_px: f32,
) -> (f32, f32, f32) {
    let clamped_scale = clamp_ui_font_scale(ui_font_scale);
    let base_prose = if prose_size_px.is_finite() {
        prose_size_px.clamp(12.0, 20.0)
    } else {
        BASE_UI_FONT_SIZE_PX
    };
    let base_code = if code_size_px.is_finite() {
        code_size_px.clamp(11.0, 18.0)
    } else {
        13.0
    };
    (clamped_scale, base_prose, base_code)
}

/// Returns `true` when GPUI's global [`Theme`] already has the exact named Shale
/// theme, appearance mode, and typography parameters applied, allowing startup
/// paths to skip redundant `Theme::change` + highlight-theme rebuilds.
#[must_use]
pub fn is_shale_theme_applied(
    theme_name: &str,
    is_dark: bool,
    ui_font_scale: f32,
    prose_size_px: f32,
    code_size_px: f32,
    cx: &App,
) -> bool {
    if !cx.has_global::<Theme>() || cx.theme().is_dark() != is_dark {
        return false;
    }
    let Some(applied) = cx.try_global::<AppliedShaleTheme>() else {
        return false;
    };
    let (scale, prose, code) =
        normalize_typography_triple(ui_font_scale, prose_size_px, code_size_px);
    applied.name == theme_name
        && applied.is_dark == is_dark
        && applied.ui_font_scale_bits == scale.to_bits()
        && applied.prose_size_bits == prose.to_bits()
        && applied.code_size_bits == code.to_bits()
}

/// Updates GPUI's global prose & mono font sizes live from explicit prose/code sizes and UI zoom scale.
pub fn apply_typography_settings(
    prose_size_px: f32,
    code_size_px: f32,
    ui_font_scale: f32,
    cx: &mut App,
) {
    let (clamped_scale, base_prose, base_code) =
        normalize_typography_triple(ui_font_scale, prose_size_px, code_size_px);
    let prose = (base_prose * clamped_scale).clamp(11.0, 28.0);
    let mono = (base_code * clamped_scale).clamp(10.0, 25.0);
    cx.set_global(UiFontScale(clamped_scale));
    Theme::update(cx, |theme| {
        theme.font_size = px(prose);
        theme.mono_font_size = px(mono);
    });
    if let Some(mut applied) = cx.try_global::<AppliedShaleTheme>().cloned() {
        applied.ui_font_scale_bits = clamped_scale.to_bits();
        applied.prose_size_bits = base_prose.to_bits();
        applied.code_size_bits = base_code.to_bits();
        cx.set_global(applied);
    }
}

/// Applies any [`ShaleThemeTokens`] (built-in or Zed-imported) atomically to GPUI's global [`Theme`].
///
/// Follows `gpui-kit`'s mutation contract: ensures `Theme::change(mode, None, cx)` has initialized
/// `mode` whenever needed, then applies all token overrides and syntax highlighting in a single
/// `Theme::update`.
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
    // Themes imported by an older version may still hold unreadable colors. Built-in themes pass
    // unchanged.
    let tokens = &tokens.with_readable_colors();
    let is_dark = tokens.appearance == ThemeAppearance::Dark;
    let mode = if is_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };

    let is_high_contrast = is_high_contrast_theme_name(&tokens.name);
    if !cx.has_global::<Theme>() || cx.theme().mode != mode {
        Theme::change(mode, None, cx);
    }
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
    // Imported themes may use a translucent `error`; flatten it so tints and ink are predictable.
    let danger_rgba = tokens.error.composite_over(tokens.background);
    let danger = core_rgba_to_hsla(danger_rgba);
    let danger_fg = core_rgba_to_hsla(contrasting_accent_foreground(
        danger_rgba,
        tokens.background,
    ));
    let danger_button = DangerButtonColors::derive(tokens, danger_rgba);
    let info_rgba = if is_dark {
        RgbaColor::rgb(0x5A, 0xB8, 0xE8)
    } else if is_high_contrast {
        RgbaColor::rgb(0x1A, 0x54, 0x80)
    } else {
        RgbaColor::rgb(0x24, 0x6B, 0x9C)
    };
    // `info` is not part of the theme, so it may not suit the surfaces of an imported one.
    let info =
        strengthen_toward_foreground(core_rgba_to_hsla(info_rgba), fg, &[bg, surface, elevated]);
    let info_rgba = hsla_to_core_rgba(info);

    let (sidebar_hover, popover_bg, muted_bg, input_border, ring, scrollbar_thumb, overlay) =
        if is_dark {
            let is_default_dark = tokens.background == RgbaColor::rgb(0x0F, 0x10, 0x13)
                && tokens.surface == RgbaColor::rgb(0x13, 0x14, 0x18)
                && tokens.elevated_surface == shale_dark_tokens().elevated_surface;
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
                    if is_high_contrast {
                        // gpui-kit fills selected outline buttons with 70% of this color. White
                        // labels need it a little darker than the (already strong) border.
                        border.blend(bg.opacity(0.10))
                    } else {
                        border.blend(fg.opacity(0.08))
                    },
                    accent.opacity(0.60),
                    fg.opacity(0.14),
                    rgba(0x00_00_00_8C).into(),
                )
            }
        } else {
            let is_default_light = tokens.background == RgbaColor::rgb(0xFF, 0xFF, 0xFF)
                && tokens.surface == RgbaColor::rgb(0xF6, 0xF6, 0xF4)
                && tokens.elevated_surface == shale_light_tokens().elevated_surface;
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
    colors.danger_foreground = danger_fg;
    // gpui-kit pairs these with `danger_foreground` too, so they must follow the theme as well.
    colors.danger_hover = bg.blend(danger.opacity(0.9));
    colors.danger_active = danger;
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

    let highlight_theme = cached_or_build_highlight_theme(tokens, mode);
    let sans_font = resolve_sans_font_family(&tokens.typography.sans_font, cx);
    let mono_font = resolve_mono_font_family(&tokens.typography.mono_font, cx);
    let resolved_mono_font = mono_font.clone();
    let (clamped_scale, base_prose, base_code) =
        normalize_typography_triple(ui_font_scale, prose_size_px, code_size_px);
    let font_size = px((base_prose * clamped_scale).clamp(11.0, 28.0));
    let mono_size = px((base_code * clamped_scale).clamp(10.0, 25.0));

    cx.set_global(UiFontScale(clamped_scale));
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
    cx.set_global(AppliedShaleTheme {
        name: tokens.name.clone(),
        is_dark,
        ui_font_scale_bits: clamped_scale.to_bits(),
        prose_size_bits: base_prose.to_bits(),
        code_size_bits: base_code.to_bits(),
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

    let derived = DerivedTextColors::derive(DerivedTextInputs::from_theme(cx.theme()));
    cx.set_global(derived);
}

/// How long the caret of a focused input blinks after the last key press or change of focus.
const CARET_BLINK_TIMEOUT: Duration = Duration::from_secs(5);

/// The Shale window that has the keyboard, if any.
struct ActiveWindow(Option<WindowId>);

impl Global for ActiveWindow {}

/// Stops the caret from blinking while no Shale window is active. In the active window, it stops
/// after [`CARET_BLINK_TIMEOUT`].
///
/// Every blink draws the whole window, also in an inactive one, where no caret is shown. The
/// composer has the focus most of the time, so an idle Shale would never sleep.
pub(crate) fn sync_caret_blink(window: &Window, cx: &mut App) {
    let this_window = window.window_handle().window_id();
    let active = cx.try_global::<ActiveWindow>().and_then(|active| active.0);
    let active = if window.is_window_active() {
        Some(this_window)
    } else {
        active.filter(|id| *id != this_window)
    };
    cx.set_global(ActiveWindow(active));

    let blink = if active.is_some() {
        CursorBlink::default().with_idle_timeout(CARET_BLINK_TIMEOUT)
    } else {
        CursorBlink::steady()
    };
    if cx.theme().cursor_blink != blink {
        Theme::global_mut(cx).cursor_blink = blink;
        // The inputs read the copy in the Base layer.
        gpui_kit::base::Theme::global_mut(cx).cursor_blink = blink;
    }
}

/// Parses a Zed theme JSON document and live-applies its first variant to GPUI's [`Theme`].
///
/// It parses on the calling thread. The Settings page parses pasted text in the background instead.
pub fn apply_zed_theme_json(json: &str, cx: &mut App) -> CoreResult<Vec<ShaleThemeTokens>> {
    let imported = import_zed_theme_json(json)?;
    if let Some(first) = imported.first() {
        apply_shale_theme(first, cx);
    }
    Ok(imported)
}

static CACHED_SHALE_DARK_HIGHLIGHT: LazyLock<Option<Arc<HighlightTheme>>> =
    LazyLock::new(|| build_highlight_theme(&shale_dark_tokens(), ThemeMode::Dark));

static CACHED_SHALE_LIGHT_HIGHLIGHT: LazyLock<Option<Arc<HighlightTheme>>> =
    LazyLock::new(|| build_highlight_theme(&shale_light_tokens(), ThemeMode::Light));

fn cached_or_build_highlight_theme(
    tokens: &ShaleThemeTokens,
    mode: ThemeMode,
) -> Option<Arc<HighlightTheme>> {
    if tokens.name == "Shale Dark"
        && mode == ThemeMode::Dark
        && tokens.background == RgbaColor::rgb(0x0F, 0x10, 0x13)
    {
        return CACHED_SHALE_DARK_HIGHLIGHT.clone();
    }
    if tokens.name == "Shale Light"
        && mode == ThemeMode::Light
        && tokens.background == RgbaColor::rgb(0xFF, 0xFF, 0xFF)
    {
        return CACHED_SHALE_LIGHT_HIGHLIGHT.clone();
    }
    build_highlight_theme(tokens, mode)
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
