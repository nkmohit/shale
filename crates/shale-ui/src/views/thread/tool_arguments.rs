//! Arguments, hints and copy buttons of a tool call.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    FontWeight, HighlightStyle, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, StyledText, div, px,
};
use shale_core::McpToolHint;

use crate::theme::{ShalePalette, UiFontScale};
use crate::views::a11y::AccessibleElementExt as _;
use crate::views::approval_args;

/// Title and behavior hints of a pending tool, as claimed by its server.
///
/// The raw tool name stays in the card header and the row says that the claims
/// are unverified, so a server cannot pass a tool off as something harmless.
pub(in crate::views) fn render_tool_hints(
    id: gpui_kit::ElementId,
    title: Option<String>,
    hints: &[McpToolHint],
    p: ShalePalette,
    ui: UiFontScale,
) -> impl IntoElement + use<> {
    let aria = title
        .iter()
        .map(String::as_str)
        .chain(hints.iter().map(|hint| hint.label()))
        .chain(["Reported by the server, not verified"])
        .collect::<Vec<_>>()
        .join(". ");
    h_flex()
        .id(id)
        .test_support()
        .a11y_static_text(aria)
        .w_full()
        .min_w_0()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .children(title.map(|title| {
            div()
                .min_w_0()
                .text_size(ui.px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .truncate()
                .child(title)
        }))
        .children(hints.iter().map(|hint| {
            let color = match hint {
                McpToolHint::Destructive => p.danger,
                McpToolHint::OpenWorld => p.warning,
                // Neutral on purpose: an unverified "Read-only" must not look
                // like Shale vouches for the call.
                McpToolHint::ReadOnly => p.muted_foreground,
            };
            let (tint, text) = match hint {
                McpToolHint::OpenWorld => (p.warning_tint(0.14), p.warning_on_tint),
                _ => (color.opacity(0.14), color),
            };
            Tag::custom(tint, text, color.opacity(0.45))
                .outline()
                .small()
                .child(
                    div()
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .whitespace_nowrap()
                        .child(hint.label()),
                )
        }))
        .child(
            div()
                .text_size(ui.px(11.))
                .text_color(p.muted_foreground)
                .whitespace_nowrap()
                .child("Reported by the server, not verified"),
        )
}

/// Copies the original tool arguments, the payload the gate will run.
pub(super) fn copy_tool_arguments(
    state: &crate::state::ShaleUiState,
    id: shale_core::ToolCallId,
) -> Option<String> {
    let arguments = state.active_messages().into_iter().find_map(|message| {
        message
            .tool_calls
            .iter()
            .find(|call| call.id == id)
            .map(|call| call.arguments.clone())
    })?;
    if approval_args::arguments_too_deep(&arguments) {
        return None;
    }
    serde_json::to_string_pretty(&arguments).ok()
}

/// Copies the full un-truncated tool output on demand.
pub(super) fn copy_tool_output(
    state: &crate::state::ShaleUiState,
    id: shale_core::ToolCallId,
) -> Option<String> {
    state.active_messages().into_iter().find_map(|message| {
        message
            .tool_calls
            .iter()
            .find(|call| call.id == id)
            .and_then(|call| call.output.as_ref())
            .map(|out| out.content.clone())
    })
}

/// Renders typed argument spans that soft-wrap inside the card.
///
/// Rows come from [`approval_args::preview_tool_arguments`]. Each row is one
/// text run, so a trailing comma stays next to its value. The box does not
/// scroll horizontally: a scroller would hide the tail of a padded command.
pub(in crate::views) fn render_syntax_json_box(
    lines: &[approval_args::ArgLine],
    id: gpui_kit::ElementId,
    aria_label: SharedString,
    p: ShalePalette,
    ui: UiFontScale,
    mono: SharedString,
) -> impl IntoElement + use<> {
    let mut box_el = v_flex()
        .id(id)
        .test_support()
        .a11y_static_text(aria_label)
        .w_full()
        .min_w_0()
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(p.muted)
        .border_1()
        .border_color(p.border_subtle)
        .font_family(mono)
        .text_size(ui.px(12.))
        .line_height(ui.px(17.))
        .text_color(p.syntax_punct);

    for line in lines {
        box_el = box_el.child(render_arg_line(line, p));
    }

    box_el
}

fn render_arg_line(line: &approval_args::ArgLine, p: ShalePalette) -> impl IntoElement {
    let mut text = String::new();
    let mut highlights = Vec::new();
    for span in &line.spans {
        let start = text.len();
        text.push_str(&span.text);
        let end = text.len();
        if start == end {
            continue;
        }
        let color = match span.kind {
            approval_args::ArgSpanKind::Whitespace | approval_args::ArgSpanKind::Punct => {
                p.syntax_punct
            }
            approval_args::ArgSpanKind::Key => p.syntax_key,
            approval_args::ArgSpanKind::String => p.syntax_string,
            approval_args::ArgSpanKind::Literal => p.syntax_number,
            approval_args::ArgSpanKind::Chip | approval_args::ArgSpanKind::Omission => p.warning,
        };
        highlights.push((start..end, HighlightStyle::from(color)));
    }
    div()
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .child(StyledText::new(text).with_highlights(highlights))
}
