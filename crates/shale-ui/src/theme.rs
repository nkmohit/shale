//! Shale theme tokens, GPUI `Theme` integration, Zed theme live import, and micro-primitives.
//!
//! All colors follow the flat, hairline-driven Shale stone palette with a single
//! Indigo accent (`#7C8CFF` dark / `#4A55D6` light).

use std::sync::Arc;

use gpui_kit::component::highlighter::{HighlightTheme, HighlightThemeStyle};
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeColor, ThemeMode};
use gpui_kit::{App, Div, Hsla, SharedString, Styled as _, div, hsla, prelude::*, px, rgb, rgba};
use serde_json::json;
use shale_core::{
    CoreResult, ProviderKind, RgbaColor, ShaleThemeTokens, ThemeAppearance, import_zed_theme_json,
};

/// Returns the default Shale Dark tokens with the Shale Indigo stone palette.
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
    tokens.text_muted = RgbaColor::rgb(0x8B, 0x8F, 0x9A);
    tokens.text_accent = RgbaColor::rgb(0x95, 0xA2, 0xFF);
    tokens.accent = RgbaColor::rgb(0x7C, 0x8C, 0xFF);
    tokens.accent_foreground = RgbaColor::rgb(0x0F, 0x10, 0x13);
    tokens.selection = RgbaColor::rgba(0x7C, 0x8C, 0xFF, 0x33);
    tokens.success = RgbaColor::rgb(0x4F, 0xD1, 0x8B);
    tokens.warning = RgbaColor::rgb(0xE8, 0xB0, 0x4B);
    tokens.error = RgbaColor::rgb(0xF0, 0x6A, 0x6A);
    tokens.syntax.keyword = RgbaColor::rgb(0xB7, 0x9C, 0xFF);
    tokens.syntax.string = RgbaColor::rgb(0x9B, 0xD8, 0xA4);
    tokens.syntax.comment = RgbaColor::rgb(0x5D, 0x61, 0x6C);
    tokens.syntax.function = RgbaColor::rgb(0x8F, 0xB4, 0xFF);
    tokens.syntax.type_name = RgbaColor::rgb(0x6F, 0xD3, 0xC7);
    tokens.syntax.number = RgbaColor::rgb(0xF0, 0xA4, 0x6A);
    tokens.syntax.operator = RgbaColor::rgb(0xA9, 0xAD, 0xB8);
    tokens.syntax.constant = RgbaColor::rgb(0xF2, 0xC2, 0x7B);
    tokens.syntax.variable = RgbaColor::rgb(0xDA, 0xDC, 0xE2);
    tokens.syntax.punctuation = RgbaColor::rgb(0x7E, 0x83, 0x8F);
    tokens
}

/// Returns the default Shale Light tokens with the warm-neutral paper-stone palette.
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
    tokens.text = RgbaColor::rgb(0x17, 0x18, 0x1C);
    tokens.text_muted = RgbaColor::rgb(0x63, 0x65, 0x6E);
    tokens.text_accent = RgbaColor::rgb(0x3B, 0x45, 0xC2);
    tokens.accent = RgbaColor::rgb(0x4A, 0x55, 0xD6);
    tokens.accent_foreground = RgbaColor::rgb(0xFF, 0xFF, 0xFF);
    tokens.selection = RgbaColor::rgba(0x4A, 0x55, 0xD6, 0x26);
    tokens.success = RgbaColor::rgb(0x1F, 0x8F, 0x55);
    tokens.warning = RgbaColor::rgb(0xB7, 0x79, 0x1F);
    tokens.error = RgbaColor::rgb(0xD2, 0x3F, 0x3F);
    tokens.syntax.keyword = RgbaColor::rgb(0x70, 0x46, 0xD6);
    tokens.syntax.string = RgbaColor::rgb(0x2E, 0x7D, 0x4F);
    tokens.syntax.comment = RgbaColor::rgb(0x9A, 0x9C, 0xA4);
    tokens.syntax.function = RgbaColor::rgb(0x30, 0x46, 0xC9);
    tokens.syntax.type_name = RgbaColor::rgb(0x0E, 0x7C, 0x72);
    tokens.syntax.number = RgbaColor::rgb(0xB8, 0x5A, 0x1C);
    tokens.syntax.operator = RgbaColor::rgb(0x4A, 0x4D, 0x57);
    tokens.syntax.constant = RgbaColor::rgb(0xA8, 0x64, 0x12);
    tokens.syntax.variable = RgbaColor::rgb(0x1E, 0x20, 0x26);
    tokens.syntax.punctuation = RgbaColor::rgb(0x6B, 0x6E, 0x78);
    tokens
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
}

impl ShalePalette {
    /// Derives the Shale palette from the active GPUI theme.
    #[must_use]
    pub fn from_app(cx: &App) -> Self {
        let t = cx.theme();
        let is_dark = t.is_dark();
        let tertiary = if is_dark {
            t.background.blend(t.muted_foreground.opacity(0.62))
        } else {
            t.background.blend(t.muted_foreground.opacity(0.60))
        };
        let (syntax_key, syntax_string, syntax_number, syntax_punct) = if is_dark {
            (
                rgb(0x8F_B4_FF).into(),
                rgb(0x9B_D8_A4).into(),
                rgb(0xF0_A4_6A).into(),
                rgb(0x7E_83_8F).into(),
            )
        } else {
            (
                rgb(0x30_46_C9).into(),
                rgb(0x2E_7D_4F).into(),
                rgb(0xB8_5A_1C).into(),
                rgb(0x6B_6E_78).into(),
            )
        };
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
        }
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

/// Applies any [`ShaleThemeTokens`] (built-in or Zed-imported) atomically to GPUI's global [`Theme`].
///
/// Follows `gpui-kit`'s mutation contract: calls `Theme::change(mode, None, cx)` first,
/// then applies all token overrides and syntax highlighting in a single `Theme::update`.
pub fn apply_shale_theme(tokens: &ShaleThemeTokens, cx: &mut App) {
    let is_dark = tokens.appearance == ThemeAppearance::Dark;
    let mode = if is_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };

    Theme::change(mode, None, cx);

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
                    rgba(0x17_18_1C_26).into(),
                    rgba(0x0F_10_13_40).into(),
                )
            } else {
                (
                    surface.blend(elevated.opacity(0.65)),
                    bg,
                    bg.blend(surface.opacity(0.55)),
                    border.blend(fg.opacity(0.10)),
                    accent.opacity(0.50),
                    fg.opacity(0.18),
                    rgba(0x0F_10_13_40).into(),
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
    colors.success_foreground = accent_fg;
    colors.warning = warning;
    colors.warning_foreground = accent_fg;
    colors.danger = danger;
    colors.danger_foreground = rgb(0xFF_FF_FF).into();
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
    let sans_font = SharedString::from(tokens.typography.sans_font.clone());
    let mono_font = SharedString::from(tokens.typography.mono_font.clone());
    let font_size = px(tokens.typography.prose_size_px);
    let mono_size = px(tokens.typography.code_size_px);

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
                rgb(0x17_18_1C).into()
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

/// Renders a crisp Shale keycap chip (`18px` height, `11px` mono, keycap bottom hairline).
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
        .text_size(px(10.5))
        .font_family(mono)
        .text_color(p.muted_foreground)
        .flex_shrink_0()
        .child(label.into())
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
