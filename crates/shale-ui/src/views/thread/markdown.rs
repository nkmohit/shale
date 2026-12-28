//! Markdown styles, buttons of code blocks, the speed line and readable model names.

use gpui_kit::base::ScrollableMask;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::text::TextViewStyle;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex};
use gpui_kit::{
    App, Axis, Display, FontWeight, Hsla, IntoElement, Overflow, ParentElement as _, PathBuilder,
    ScrollHandle, StyleRefinement, Styled as _, Window, canvas, div, point, px,
};

use crate::theme::{ShalePalette, UiFontScale};

/// Renders a 48x14px live token-rate sparkline canvas for active streaming turns.
pub(super) fn render_sparkline(
    samples: Vec<f32>,
    stroke_color: Hsla,
    ui: UiFontScale,
) -> impl IntoElement {
    canvas(
        move |_bounds, _window, _cx| samples,
        move |bounds, samples, window, _cx| {
            if samples.len() < 2 {
                return;
            }
            let min_v = samples.iter().copied().fold(f32::INFINITY, f32::min);
            let max_v = samples.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let span = (max_v - min_v).max(10.0);
            let w: f32 = bounds.size.width.into();
            let h: f32 = bounds.size.height.into();
            if w <= 1.0 || h <= 1.0 {
                return;
            }
            let step_x = w / (samples.len() - 1) as f32;
            let mut builder = PathBuilder::stroke(px(1.25));
            for (i, val) in samples.iter().enumerate() {
                let x = bounds.origin.x + px(i as f32 * step_x);
                let norm = ((val - min_v) / span).clamp(0.0, 1.0);
                let y = bounds.origin.y + px(h - 1.5 - norm * (h - 3.0));
                if i == 0 {
                    builder.move_to(point(x, y));
                } else {
                    builder.line_to(point(x, y));
                }
            }
            if let Ok(path) = builder.build() {
                window.paint_path(path, stroke_color);
            }
        },
    )
    .w(ui.px(48.))
    .h(ui.px(14.))
}

/// Keeps a sideways swipe over a code block with long lines inside that block, as tables do.
///
/// gpui-kit covers a code block with a wheel mask for the vertical axis only. gpui does not stop a
/// scroll event at the element that used it, so without a horizontal mask one swipe would move the
/// code and every scroller around it, such as the Arena column track. Blocks whose lines all fit
/// get no mask, so a swipe over them still reaches the scroller outside.
fn code_block_sideways_mask(
    block: &gpui_kit::base::text::CodeBlock,
    window: &mut Window,
    cx: &mut App,
) -> Option<impl IntoElement> {
    // gpui-kit does not hand out the block's scroll handle. This is the key it stores the handle
    // under, and the action bar is built in the same element scope, so both get the same handle.
    let scroll_key = ("codeblock-scroll", block.span?.start);
    let scroll_handle = window
        .use_keyed_state(scroll_key, cx, |_, _| ScrollHandle::default())
        .read(cx)
        .clone();
    // The action bar only covers a corner, so the mask is placed over the block by hand. The block
    // is laid out before its actions, so the handle already has this frame's size.
    let mask = canvas(
        move |_, window, cx| {
            if scroll_handle.max_offset().x <= px(0.5) {
                return None;
            }
            let viewport = scroll_handle.bounds();
            let mut mask = div()
                .relative()
                .w(viewport.size.width)
                .h(viewport.size.height)
                .child(ScrollableMask::new(Axis::Horizontal, &scroll_handle))
                .into_any_element();
            mask.prepaint_as_root(viewport.origin, viewport.size.into(), window, cx);
            Some(mask)
        },
        |_, mask, window, cx| {
            if let Some(mut mask) = mask {
                mask.paint(window, cx);
            }
        },
    )
    .absolute()
    .size_0();
    Some(mask)
}

/// Shared corner action bar for Markdown fenced code blocks (`lang` pill + `Copy` button).
pub fn code_block_copy_actions(
    block: &gpui_kit::base::text::CodeBlock,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let code = block.code();
    let lang = block
        .lang()
        .map(|l| l.to_lowercase())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "code".into());
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let sideways_mask = code_block_sideways_mask(block, window, cx);
    h_flex()
        .children(sideways_mask)
        .gap(px(6.))
        .items_center()
        .px(px(4.))
        .child(
            div()
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(lang),
        )
        .child(
            Button::new("copy-code-block")
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .label("Copy")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(code.to_string()));
                }),
        )
}

/// Corner action bar for chat Markdown fenced code blocks (`lang` pill + `Open in Pane` + `Copy`).
pub(crate) fn code_block_actions_with_pane(
    block: &gpui_kit::base::text::CodeBlock,
    workspace: gpui_kit::WeakEntity<crate::views::ShaleRootView>,
    msg_id: shale_core::MessageId,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let code = block.code();
    let code_for_pane = code.to_string();
    let raw_lang = block.lang().map(|l| l.to_string());
    let lang = raw_lang
        .as_deref()
        .map(|l| l.to_lowercase())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "code".into());
    let p = ShalePalette::from_app(cx);
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let sideways_mask = code_block_sideways_mask(block, window, cx);
    h_flex()
        .children(sideways_mask)
        .gap(px(4.))
        .items_center()
        .px(px(4.))
        .child(
            div()
                .text_size(ui.px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child(lang),
        )
        .child(
            Button::new("open-code-block-in-pane")
                .ghost()
                .xsmall()
                .icon(IconName::ExternalLink)
                .label("Open in pane")
                .tooltip("Open in artifact / diff side pane")
                .on_click(move |_, window, cx| {
                    let _ = workspace.update(cx, |this, cx| {
                        this.open_artifact_from_code_block(
                            msg_id,
                            raw_lang.clone(),
                            code_for_pane.clone(),
                            window,
                            cx,
                        );
                    });
                }),
        )
        .child(
            Button::new("copy-code-block")
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .label("Copy")
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(code.to_string()));
                }),
        )
}

/// Builds Shale's [`TextViewStyle`] with horizontal-scroll nowrap code blocks, adaptive tables, and tight headings.
#[must_use]
pub fn build_markdown_style(p: ShalePalette) -> TextViewStyle {
    build_markdown_style_with_typography(p, 14.0, 1.55, UiFontScale::default())
}

/// Builds Shale's [`TextViewStyle`] scaled to the active `prose_size_px` (`12.0..=20.0`)
/// and `line_height` (`1.3..=1.9`), with heading sizes enlarged by the UI zoom `ui`.
#[must_use]
pub fn build_markdown_style_with_typography(
    p: ShalePalette,
    prose_size_px: f32,
    line_height: f32,
    ui: UiFontScale,
) -> TextViewStyle {
    let prose = prose_size_px.clamp(12.0, 20.0);
    let lh = line_height.clamp(1.3, 1.9);
    let gap_rem = (0.45 * (lh / 1.55)).clamp(0.32, 0.70);

    let mut code_block = StyleRefinement::default()
        .max_h(px(400.))
        .pt(ui.px(22.))
        .pb(px(8.))
        .px(px(12.))
        .rounded_md()
        .border_1()
        .border_color(p.border)
        .bg(p.muted);
    // As a plain block, the text is laid out at the width of the box, so gpui sees nothing to scroll
    // sideways and cuts long lines. A grid column grows to the longest line instead.
    code_block.display = Some(Display::Grid);
    code_block.overflow.x = Some(Overflow::Scroll);
    code_block.overflow.y = Some(Overflow::Scroll);
    code_block.text.white_space = Some(gpui_kit::WhiteSpace::Nowrap);

    let mut table = StyleRefinement::default()
        .rounded(px(8.))
        .border_1()
        .border_color(p.border);
    table.overflow.x = Some(Overflow::Scroll);

    let table_head = StyleRefinement::default().bg(p.muted);
    // Explicit pixel horizontal cell padding overrides `gpui-kit`'s default `.px_3()`
    // (`0.75rem` per side) so `table_cell_padding_x` matches the actual rendered padding
    // at every `rem_size` / UI font scale (85%–140% and 12px–20px prose). Without this,
    // `gpui-kit` budgets a fixed `24px` (`CELL_PAD_PX`) while `.px_3()` expands with
    // `rem_size` (e.g. `29.4px` at 140%), shrinking available cell text width and causing
    // short words and numbers (`Budget`, `#9999`, `10,000`) to wrap mid-word / mid-digit.
    let table_cell = StyleRefinement::default().px(px(12.)).py(px(7.));

    TextViewStyle::default()
        .paragraph_gap(gpui_kit::rems(gap_rem))
        .heading_font_size(move |level, _base| match level {
            1 => ui.px((prose + 2.0).clamp(14.0, 24.0)),
            2 => ui.px((prose + 1.0).clamp(13.0, 22.0)),
            3 => ui.px(prose),
            4 => ui.px((prose - 1.0).clamp(11.0, 19.0)),
            _ => ui.px((prose - 1.0).clamp(11.0, 19.0)),
        })
        .code_block(code_block)
        .table(table)
        .table_head(table_head)
        .table_cell(table_cell)
}

/// Builds Shale's hanging blockquote container refinement (`border_l_2` primary accent + `14px` indent).
#[must_use]
pub fn build_blockquote_style(p: ShalePalette) -> StyleRefinement {
    StyleRefinement::default()
        .border_l_2()
        .border_color(p.primary.opacity(0.55))
        .pl(px(14.))
        .ml(px(-2.))
        .text_color(p.muted_foreground)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HslaBits([u32; 4]);

impl HslaBits {
    fn of(c: Hsla) -> Self {
        Self([c.h.to_bits(), c.s.to_bits(), c.l.to_bits(), c.a.to_bits()])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BaseMarkdownStyleKey {
    is_dark: bool,
    prose_bits: u32,
    line_height_bits: u32,
    ui_bits: u32,
    foreground: HslaBits,
    theme_muted_foreground: HslaBits,
    palette_muted_foreground: HslaBits,
    link: HslaBits,
    link_hover: HslaBits,
    selection: HslaBits,
    theme_muted: HslaBits,
    palette_muted: HslaBits,
    theme_border: HslaBits,
    palette_border: HslaBits,
    palette_primary: HslaBits,
    table_head_fg: HslaBits,
    table_hover: HslaBits,
    accent: HslaBits,
}

/// Returns a cached [`gpui_kit::base::TextViewStyle`] with Shale's code-block, table, heading,
/// and blockquote styles already baked in.
///
/// Reuses the built style across message rows and frames so `TextView::request_layout` skips
/// per-row `StyleRefinement` construction, closure allocation, and `blockquote_style` re-refinement.
#[must_use]
pub(crate) fn cached_base_markdown_style(
    p: ShalePalette,
    prose_size_px: f32,
    line_height: f32,
    ui: UiFontScale,
    cx: &App,
) -> gpui_kit::base::TextViewStyle {
    use std::cell::RefCell;

    let theme = cx.theme();
    let prose = prose_size_px.clamp(12.0, 20.0);
    let lh = line_height.clamp(1.3, 1.9);
    let key = BaseMarkdownStyleKey {
        is_dark: theme.is_dark(),
        prose_bits: prose.to_bits(),
        line_height_bits: lh.to_bits(),
        ui_bits: ui.factor().to_bits(),
        foreground: HslaBits::of(theme.foreground),
        theme_muted_foreground: HslaBits::of(theme.muted_foreground),
        palette_muted_foreground: HslaBits::of(p.muted_foreground),
        link: HslaBits::of(theme.link),
        link_hover: HslaBits::of(theme.link_hover),
        selection: HslaBits::of(theme.selection),
        theme_muted: HslaBits::of(theme.muted),
        palette_muted: HslaBits::of(p.muted),
        theme_border: HslaBits::of(theme.border),
        palette_border: HslaBits::of(p.border),
        palette_primary: HslaBits::of(p.primary),
        table_head_fg: HslaBits::of(theme.table_head_foreground),
        table_hover: HslaBits::of(theme.table_hover),
        accent: HslaBits::of(theme.accent),
    };

    const CACHE_CAPACITY: usize = 4;
    thread_local! {
        static CACHE: RefCell<Vec<(BaseMarkdownStyleKey, gpui_kit::base::TextViewStyle)>> =
            const { RefCell::new(Vec::new()) };
    }

    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((_, style)) = cache.iter().find(|(k, _)| *k == key) {
            return style.clone();
        }

        let gap_rem = (0.45 * (lh / 1.55)).clamp(0.32, 0.70);
        let mut code_block = StyleRefinement::default()
            .max_h(px(400.))
            .pt(ui.px(22.))
            .pb(px(8.))
            .px(px(12.))
            .rounded_md()
            .border_1()
            .border_color(p.border)
            .bg(p.muted);
        code_block.display = Some(Display::Grid);
        code_block.overflow.x = Some(Overflow::Scroll);
        code_block.overflow.y = Some(Overflow::Scroll);
        code_block.text.white_space = Some(gpui_kit::WhiteSpace::Nowrap);

        let mut table = StyleRefinement::default()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border);
        table.overflow.x = Some(Overflow::Scroll);

        let table_head = StyleRefinement::default()
            .bg(p.muted)
            .text_color(theme.table_head_foreground);
        let table_cell = StyleRefinement::default().px(px(12.)).py(px(7.));

        let style = gpui_kit::base::TextViewStyle::default()
            .with_foreground(theme.foreground)
            .with_muted_foreground(theme.muted_foreground)
            .with_link(theme.link)
            .with_link_hover(theme.link_hover)
            .with_selection(theme.selection)
            .with_code_background(theme.muted)
            .with_border(theme.border)
            .with_paragraph_gap(gpui_kit::rems(gap_rem))
            .with_heading(move |level| {
                let text_size = match level {
                    1 => ui.px((prose + 2.0).clamp(14.0, 24.0)),
                    2 => ui.px((prose + 1.0).clamp(13.0, 22.0)),
                    3 => ui.px(prose),
                    4 => ui.px((prose - 1.0).clamp(11.0, 19.0)),
                    _ => ui.px((prose - 1.0).clamp(11.0, 19.0)),
                };
                StyleRefinement::default().text_size(text_size)
            })
            .with_code_block(code_block)
            .with_table(table)
            .with_table_head(table_head)
            .with_table_cell(table_cell)
            .with_table_row_hover(theme.table_hover)
            .with_inline_code(gpui_kit::HighlightStyle {
                background_color: Some(theme.accent),
                ..Default::default()
            })
            .with_blockquote_style(build_blockquote_style(p))
            .with_dark(theme.is_dark());

        if cache.len() >= CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push((key, style.clone()));
        style
    })
}

pub(super) fn friendly_model_name(model_id: &str) -> gpui_kit::SharedString {
    use gpui_kit::SharedString;
    match model_id {
        "claude-opus-5-5" | "claude-opus-5.5" | "anthropic/claude-opus-5.5" => {
            SharedString::new_static("Claude Opus 5.5")
        }
        "claude-sonnet-5-5" | "claude-sonnet-5.5" | "anthropic/claude-sonnet-5.5" => {
            SharedString::new_static("Claude Sonnet 5.5")
        }
        "claude-haiku-5-5" | "claude-haiku-5.5" | "anthropic/claude-haiku-5.5" => {
            SharedString::new_static("Claude Haiku 5.5")
        }
        "claude-fable-5-2" | "claude-fable-5.2" | "anthropic/claude-fable-5.2" => {
            SharedString::new_static("Claude Fable 5.2")
        }
        "gpt-6.3-astra" | "openai/gpt-6.3-astra" => SharedString::new_static("GPT-6.3 Astra"),
        "gpt-6.2-sol" | "openai/gpt-6.2-sol" => SharedString::new_static("GPT-6.2 Sol"),
        "gpt-6.1-terra" | "openai/gpt-6.1-terra" => SharedString::new_static("GPT-6.1 Terra"),
        "gpt-6-luna" | "openai/gpt-6-luna" => SharedString::new_static("GPT-6 Luna"),
        "gemini-4-carbon" | "google/gemini-4-carbon" => SharedString::new_static("Gemini 4 Carbon"),
        "gemini-4-neon" | "google/gemini-4-neon" => SharedString::new_static("Gemini 4 Neon"),
        "gemini-4-hydrogen" | "google/gemini-4-hydrogen" => {
            SharedString::new_static("Gemini 4 Hydrogen")
        }
        "qwen4:35b-a3b" => SharedString::new_static("Qwen 4 35B A3B"),
        // Older ids still appear on imported and historical threads.
        "claude-sonnet-4-20250514" => SharedString::new_static("Claude Sonnet 4"),
        "claude-opus-4-20250514" => SharedString::new_static("Claude Opus 4"),
        "gpt-4.1" => SharedString::new_static("GPT-4.1"),
        "gpt-4.1-mini" => SharedString::new_static("GPT-4.1 Mini"),
        "gpt-4o" => SharedString::new_static("GPT-4o"),
        "o4-mini" => SharedString::new_static("o4-mini"),
        "gemini-2.5-pro" => SharedString::new_static("Gemini 2.5 Pro"),
        "gemini-2.5-flash" => SharedString::new_static("Gemini 2.5 Flash"),
        "llama3.3:70b" => SharedString::new_static("Llama 3.3 70B"),
        other => SharedString::from(title_case_model_id(other)),
    }
}

/// Turns an unknown model id into a readable label (`claude-haiku-5-5` → `Claude Haiku 5 5`).
fn title_case_model_id(model_id: &str) -> String {
    let bare = model_id.rsplit('/').next().unwrap_or(model_id);
    bare.split(['-', '_', ':'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) if first.is_ascii_alphabetic() => {
                    let mut titled = String::new();
                    titled.push(first.to_ascii_uppercase());
                    titled.push_str(chars.as_str());
                    titled
                }
                Some(first) => {
                    let mut titled = String::new();
                    titled.push(first);
                    titled.push_str(chars.as_str());
                    titled
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Formats a throughput rate as `"{n} tok/s"`, returning `None` when the rate
/// is zero, non-finite, or would round to `"0 tok/s"`.
pub(crate) fn format_tokens_per_sec(tokens_per_sec: f64) -> Option<String> {
    if !tokens_per_sec.is_finite() || tokens_per_sec < 0.5 {
        return None;
    }
    let rounded = tokens_per_sec.round().max(1.0);
    Some(format!("{rounded:.0} tok/s"))
}
