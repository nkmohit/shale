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
                .label("Open in Pane")
                .tooltip("Open in Artifact / Diff Side Pane")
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

pub(super) fn friendly_model_name(model_id: &str) -> String {
    match model_id {
        "claude-opus-5-5" | "claude-opus-5.5" | "anthropic/claude-opus-5.5" => {
            "Claude Opus 5.5".into()
        }
        "claude-sonnet-5-5" | "claude-sonnet-5.5" | "anthropic/claude-sonnet-5.5" => {
            "Claude Sonnet 5.5".into()
        }
        "claude-haiku-5-5" | "claude-haiku-5.5" | "anthropic/claude-haiku-5.5" => {
            "Claude Haiku 5.5".into()
        }
        "claude-fable-5-2" | "claude-fable-5.2" | "anthropic/claude-fable-5.2" => {
            "Claude Fable 5.2".into()
        }
        "gpt-6.3-astra" | "openai/gpt-6.3-astra" => "GPT-6.3 Astra".into(),
        "gpt-6.2-sol" | "openai/gpt-6.2-sol" => "GPT-6.2 Sol".into(),
        "gpt-6.1-terra" | "openai/gpt-6.1-terra" => "GPT-6.1 Terra".into(),
        "gpt-6-luna" | "openai/gpt-6-luna" => "GPT-6 Luna".into(),
        "gemini-4-carbon" | "google/gemini-4-carbon" => "Gemini 4 Carbon".into(),
        "gemini-4-neon" | "google/gemini-4-neon" => "Gemini 4 Neon".into(),
        "gemini-4-hydrogen" | "google/gemini-4-hydrogen" => "Gemini 4 Hydrogen".into(),
        "qwen4:35b-a3b" => "Qwen 4 35B A3B".into(),
        // Older ids still appear on imported and historical threads.
        "claude-sonnet-4-20250514" => "Claude Sonnet 4".into(),
        "claude-opus-4-20250514" => "Claude Opus 4".into(),
        "gpt-4.1" => "GPT-4.1".into(),
        "gpt-4.1-mini" => "GPT-4.1 Mini".into(),
        "gpt-4o" => "GPT-4o".into(),
        "o4-mini" => "o4-mini".into(),
        "gemini-2.5-pro" => "Gemini 2.5 Pro".into(),
        "gemini-2.5-flash" => "Gemini 2.5 Flash".into(),
        "llama3.3:70b" => "Llama 3.3 70B".into(),
        other => title_case_model_id(other),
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
