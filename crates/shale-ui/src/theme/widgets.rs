//! Small elements that many views share.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{
    AnyView, App, Div, FontWeight, Hsla, Pixels, SharedString, Styled as _, Window, div,
    prelude::*, px, rgb,
};
use shale_core::ProviderKind;

use super::fonts::tabular_mono_features;
use super::palette::ShalePalette;
use super::zoom::UiFontScale;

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

/// Widest a text tooltip may get before its text wraps.
const TOOLTIP_MAX_WIDTH: Pixels = px(320.);

/// Builds a text tooltip the way the GPUI `Tooltip` example does.
///
/// Without a maximum width, GPUI lays a long text out on one line, which is cut off
/// at the edge of the window.
pub fn text_tooltip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |window, cx| {
        let text = text.clone();
        gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
            div()
                .id("text-tooltip")
                .test_support()
                .max_w(TOOLTIP_MAX_WIDTH)
                .child(div().child(text.clone()).test_text(text.clone()))
        })
        .build(window, cx)
    }
}

/// Renders a crisp Shale keycap chip (`18px` height, `11px` medium tabular mono, nowrap).
#[must_use]
pub fn kbd_chip(label: impl Into<SharedString>, cx: &App) -> Div {
    let p = ShalePalette::from_app(cx);
    let ui = UiFontScale::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    div()
        .flex()
        .items_center()
        .justify_center()
        .h(ui.px(18.))
        .min_w(ui.px(18.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(p.elevated)
        .border_1()
        .border_color(p.border)
        .border_b_2()
        .text_size(ui.px(11.))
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
