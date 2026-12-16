//! Native GPUI LaTeX math and Mermaid diagram rendering for chat messages.
//!
//! Splits message Markdown with [`shale_core::markdown::split_rich_blocks`], keeps
//! plain Markdown on the single-`TextView` fast path, and renders closed display
//! math (`$$...$$`, `\[...\]`) and Mermaid diagrams (`flowchart`, `sequenceDiagram`,
//! `stateDiagram-v2`) using pure-Rust GPUI primitives and `PathBuilder` vectors.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, FontWeight, Hsla, IntoElement, ParentElement as _, PathBuilder,
    SharedString, Styled as _, WeakEntity, canvas, div, point, prelude::*, px,
};
use shale_core::MessageId;
use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_rich_blocks};
use shale_core::math::{
    AccentKind, MathNode, MathSpace, MathStyle, MatrixStyle, find_math_spans, parse_latex_detailed,
    render_inline_math_unicode,
};
use shale_core::mermaid::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, LayoutPoint, NodeShape,
    parse_and_layout_mermaid,
};

use crate::theme::{ShalePalette, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::thread::{
    build_blockquote_style, build_markdown_style_with_typography, code_block_actions_with_pane,
    code_block_copy_actions,
};

/// Maximum recursion depth when translating a [`MathNode`] AST into nested GPUI boxes.
const MAX_MATH_RENDER_DEPTH: usize = 16;

/// Renders a message body, seamlessly mixing Markdown, native LaTeX math display cards,
/// inline Unicode math, and native GPUI Mermaid vector diagrams.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_rich_message_body(
    msg_id: MessageId,
    row_ix: usize,
    content: &str,
    is_assistant: bool,
    is_streaming: bool,
    reduced_motion: bool,
    workspace: Option<WeakEntity<ShaleRootView>>,
    prose_size_px: f32,
    line_height: f32,
    p: ShalePalette,
    cx: &App,
) -> AnyElement {
    let md_style = build_markdown_style_with_typography(p, prose_size_px, line_height);
    let bq_style = build_blockquote_style(p);
    let blocks = split_rich_blocks(content);
    let enable_stream_fade = is_assistant && is_streaming && !reduced_motion;

    let has_rich_card = blocks
        .iter()
        .any(|b| matches!(b, RichBlock::MathDisplay { .. } | RichBlock::Mermaid { .. }));

    let has_inline_math = !has_rich_card
        && blocks.iter().any(|b| match b {
            RichBlock::Markdown(mb) if !matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) => {
                !find_math_spans(mb.as_str(content)).is_empty()
            }
            _ => false,
        });

    // Fast path for plain Markdown messages (zero overhead for 10k-message threads).
    if !has_rich_card && !has_inline_math {
        let md_id: SharedString = format!("msg-md-{}", msg_id.as_uuid()).into();
        let tv = TextView::markdown(md_id, content.to_owned())
            .style(md_style)
            .blockquote_style(bq_style)
            .selectable(true)
            .stream_fade(enable_stream_fade);
        return if let Some(ws) = workspace {
            tv.code_block_actions(move |block, window, cx| {
                code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
            })
            .into_any_element()
        } else {
            tv.code_block_actions(code_block_copy_actions)
                .into_any_element()
        };
    }

    let mut children: Vec<AnyElement> = Vec::with_capacity(blocks.len());
    let mut md_buf = String::new();
    let mut md_chunk_idx = 0usize;

    let flush_markdown = |buf: &mut String, chunk_idx: &mut usize, out: &mut Vec<AnyElement>| {
        if buf.trim().is_empty() {
            buf.clear();
            return;
        }
        let chunk = std::mem::take(buf);
        let id: SharedString = format!("msg-md-{}-{chunk_idx}", msg_id.as_uuid()).into();
        *chunk_idx += 1;
        let tv = TextView::markdown(id, chunk)
            .style(md_style.clone())
            .blockquote_style(bq_style.clone())
            .selectable(true)
            .stream_fade(enable_stream_fade);
        if let Some(ws) = workspace.clone() {
            out.push(
                tv.code_block_actions(move |block, window, cx| {
                    code_block_actions_with_pane(block, ws.clone(), msg_id, window, cx)
                })
                .into_any_element(),
            );
        } else {
            out.push(
                tv.code_block_actions(code_block_copy_actions)
                    .into_any_element(),
            );
        }
    };

    for (block_idx, block) in blocks.into_iter().enumerate() {
        match block {
            RichBlock::Markdown(mb) => {
                let raw = mb.as_str(content);
                if !md_buf.is_empty() && !md_buf.ends_with("\n\n") {
                    if md_buf.ends_with('\n') {
                        md_buf.push('\n');
                    } else {
                        md_buf.push_str("\n\n");
                    }
                }
                if matches!(mb.kind, MarkdownBlockKind::CodeFence { .. }) {
                    md_buf.push_str(raw);
                } else if !find_math_spans(raw).is_empty() {
                    md_buf.push_str(&render_inline_math_unicode(raw));
                } else {
                    md_buf.push_str(raw);
                }
            }
            RichBlock::MathDisplay { source, closed, .. } => {
                flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);
                children.push(
                    render_math_display_card(row_ix, block_idx, &source, closed, p, cx)
                        .into_any_element(),
                );
            }
            RichBlock::Mermaid { source, closed, .. } => {
                flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);
                children.push(
                    render_mermaid_diagram_card(row_ix, block_idx, &source, closed, p, cx)
                        .into_any_element(),
                );
            }
        }
    }

    flush_markdown(&mut md_buf, &mut md_chunk_idx, &mut children);

    v_flex()
        .w_full()
        .gap(px(10.))
        .children(children)
        .into_any_element()
}

/// Renders a display LaTeX math block inside a centered hairline card with `Math` badge
/// and a `Copy LaTeX` action.
fn render_math_display_card(
    row_ix: usize,
    block_idx: usize,
    source: &str,
    closed: bool,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement {
    let mono = cx.theme().mono_font_family.clone();
    let trimmed = source.trim();
    let copy_latex = trimmed.to_owned();

    let parsed = if closed {
        Some(parse_latex_detailed(trimmed))
    } else {
        None
    };
    let unicode_label = parsed
        .as_ref()
        .map(|pm| pm.ast.render_unicode())
        .unwrap_or_else(|| trimmed.to_owned());

    let card_id: SharedString = format!("math-card-r{row_ix}-b{block_idx}").into();
    let copy_id: SharedString = format!("copy-latex-r{row_ix}-b{block_idx}").into();

    let body = if let Some(pm) = parsed {
        if pm.ast.is_empty() {
            div()
                .text_size(px(13.))
                .font_family(mono.clone())
                .text_color(p.muted_foreground)
                .child(trimmed.to_owned())
                .into_any_element()
        } else {
            render_math_node(&pm.ast, 0, p, &mono, false).into_any_element()
        }
    } else {
        div()
            .w_full()
            .text_size(px(12.5))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .child(trimmed.to_owned())
            .into_any_element()
    };

    v_flex()
        .id(card_id)
        .test_support()
        .aria_label(format!("Math: {unicode_label}"))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(px(30.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .items_center()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary)
                                .whitespace_nowrap()
                                .child("Math"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(if closed {
                                    "LaTeX"
                                } else {
                                    "LaTeX · streaming"
                                }),
                        ),
                )
                .child(
                    Button::new(copy_id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("Copy LaTeX")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_latex.clone()));
                        }),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "math-scroll-r{row_ix}-b{block_idx}"
                )))
                .w_full()
                .overflow_x_scroll()
                .px(px(20.))
                .py(px(18.))
                .flex()
                .items_center()
                .justify_center()
                .child(body),
        )
}

/// Translates a [`MathNode`] AST into crisp nested GPUI flex/box primitives with real
/// stacked fractions, radical overbars, script offsets, and delimited matrices.
fn render_math_node(
    node: &MathNode,
    depth: usize,
    p: ShalePalette,
    mono: &SharedString,
    compact: bool,
) -> AnyElement {
    let base_px = if compact { 13.0 } else { 17.0 };
    let script_px = if compact { 10.5 } else { 12.0 };

    if depth >= MAX_MATH_RENDER_DEPTH {
        return div()
            .text_size(px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(node.render_unicode())
            .into_any_element();
    }

    match node {
        MathNode::Row(items) => {
            let mut row = h_flex().items_center().gap(px(2.));
            for item in items {
                row = row.child(render_math_node(item, depth + 1, p, mono, compact));
            }
            row.into_any_element()
        }
        MathNode::Number(n) => div()
            .text_size(px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .font_features(tabular_mono_features())
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(n.clone())
            .into_any_element(),
        MathNode::Identifier(ident) => div()
            .text_size(px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(ident.clone())
            .into_any_element(),
        MathNode::Operator(op) => {
            let is_big_op = matches!(op.as_str(), "∑" | "∫" | "∏" | "∮" | "∬" | "∭");
            let is_rel = matches!(
                op.as_str(),
                "=" | "≠"
                    | "≈"
                    | "≡"
                    | "≤"
                    | "≥"
                    | "<"
                    | ">"
                    | "→"
                    | "⇒"
                    | "↔"
                    | "⇔"
                    | "+"
                    | "−"
                    | "-"
                    | "±"
                    | "×"
                    | "·"
                    | "∈"
                    | "∉"
                    | "⊂"
                    | "⊆"
            );
            div()
                .px(px(if is_rel { 4. } else { 1. }))
                .text_size(px(if is_big_op { base_px + 5.0 } else { base_px }))
                .font_weight(if is_big_op {
                    FontWeight::NORMAL
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if is_big_op { p.primary } else { p.foreground })
                .whitespace_nowrap()
                .child(op.clone())
                .into_any_element()
        }
        MathNode::Text(t) => div()
            .px(px(2.))
            .text_size(px(base_px - 1.5))
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(t.clone())
            .into_any_element(),
        MathNode::RawFallback(raw) => div()
            .text_size(px(base_px - 2.0))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(raw.clone())
            .into_any_element(),
        MathNode::Space(space) => {
            let w = match space {
                MathSpace::Negative => 0.0,
                MathSpace::Thin => 3.0,
                MathSpace::Medium => 6.0,
                MathSpace::Thick => 8.0,
                MathSpace::Quad => 14.0,
                MathSpace::QQuad => 24.0,
            };
            div().w(px(w)).flex_shrink_0().into_any_element()
        }
        MathNode::Fraction {
            numerator,
            denominator,
        } => v_flex()
            .items_center()
            .justify_center()
            .px(px(5.))
            .gap(px(2.))
            .flex_shrink_0()
            .child(
                div()
                    .px(px(3.))
                    .child(render_math_node(numerator, depth + 1, p, mono, true)),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(18.))
                    .h(px(1.25))
                    .bg(p.foreground.opacity(0.75)),
            )
            .child(
                div()
                    .px(px(3.))
                    .child(render_math_node(denominator, depth + 1, p, mono, true)),
            )
            .into_any_element(),
        MathNode::Radical { index, radicand } => h_flex()
            .items_center()
            .flex_shrink_0()
            .when_some(index.as_ref(), |this, idx| {
                this.child(
                    div()
                        .pb(px(9.))
                        .text_size(px(script_px))
                        .text_color(p.muted_foreground)
                        .child(idx.render_unicode()),
                )
            })
            .child(
                div()
                    .text_size(px(base_px + 2.0))
                    .text_color(p.primary)
                    .child("√"),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(p.foreground.opacity(0.70))
                    .pt(px(1.))
                    .px(px(3.))
                    .child(render_math_node(radicand, depth + 1, p, mono, compact)),
            )
            .into_any_element(),
        MathNode::Superscript { base, sup } => h_flex()
            .items_start()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, mono, compact))
            .child(
                div()
                    .mt(px(-3.))
                    .text_size(px(script_px))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child(sup.render_unicode()),
            )
            .into_any_element(),
        MathNode::Subscript { base, sub } => h_flex()
            .items_end()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, mono, compact))
            .child(
                div()
                    .mb(px(-3.))
                    .text_size(px(script_px))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .child(sub.render_unicode()),
            )
            .into_any_element(),
        MathNode::SubSuperscript { base, sub, sup } => h_flex()
            .items_center()
            .gap(px(1.))
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, mono, compact))
            .child(
                v_flex()
                    .justify_between()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(script_px - 1.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(sup.render_unicode()),
                    )
                    .child(
                        div()
                            .text_size(px(script_px - 1.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(sub.render_unicode()),
                    ),
            )
            .into_any_element(),
        MathNode::Delimited { left, right, body } => {
            let is_tall = matches!(
                body.as_ref(),
                MathNode::Fraction { .. } | MathNode::Matrix { .. }
            );
            let delim_px = if is_tall {
                base_px + 13.0
            } else {
                base_px + 2.0
            };
            h_flex()
                .items_center()
                .gap(px(2.))
                .flex_shrink_0()
                .when(!left.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(delim_px))
                            .font_weight(if is_tall {
                                FontWeight::LIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.muted_foreground)
                            .child(left.clone()),
                    )
                })
                .child(render_math_node(body, depth + 1, p, mono, compact))
                .when(!right.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(delim_px))
                            .font_weight(if is_tall {
                                FontWeight::LIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.muted_foreground)
                            .child(right.clone()),
                    )
                })
                .into_any_element()
        }
        MathNode::Accent { kind, body } => {
            let rendered = MathNode::Accent {
                kind: *kind,
                body: body.clone(),
            }
            .render_unicode();
            let overline = matches!(kind, AccentKind::Overline | AccentKind::Bar);
            div()
                .when(
                    overline && body.render_unicode().chars().count() > 1,
                    |this| this.border_t_1().border_color(p.foreground.opacity(0.75)),
                )
                .text_size(px(base_px))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(if overline && body.render_unicode().chars().count() > 1 {
                    body.render_unicode()
                } else {
                    rendered
                })
                .into_any_element()
        }
        MathNode::Matrix { style, rows } => {
            let mut grid = v_flex().gap(px(6.)).px(px(6.));
            for row in rows {
                let mut r_el = h_flex().gap(px(14.)).items_center().justify_center();
                for cell in row {
                    r_el = r_el.child(render_math_node(cell, depth + 1, p, mono, true));
                }
                grid = grid.child(r_el);
            }
            let (left_border, right_border) = match style {
                MatrixStyle::Bracket | MatrixStyle::Paren | MatrixStyle::Pipe => (true, true),
                MatrixStyle::DoublePipe => (true, true),
                MatrixStyle::Cases => (true, false),
                MatrixStyle::Brace => (true, true),
                MatrixStyle::Plain | MatrixStyle::Aligned => (false, false),
            };
            let radius = match style {
                MatrixStyle::Paren => px(8.),
                MatrixStyle::Brace | MatrixStyle::Cases => px(6.),
                _ => px(2.),
            };
            div()
                .px(px(4.))
                .py(px(4.))
                .rounded(radius)
                .when(left_border, |this| {
                    this.border_l_2().border_color(p.muted_foreground)
                })
                .when(right_border, |this| {
                    this.border_r_2().border_color(p.muted_foreground)
                })
                .child(grid)
                .into_any_element()
        }
        MathNode::Styled { style, body } => {
            let rendered = MathNode::Styled {
                style: *style,
                body: body.clone(),
            }
            .render_unicode();
            let mut el = div()
                .text_size(px(base_px))
                .text_color(p.foreground)
                .whitespace_nowrap();
            if *style == MathStyle::Bold {
                el = el.font_weight(FontWeight::BOLD);
            } else if *style == MathStyle::Monospace {
                el = el.font_family(mono.clone());
            } else {
                el = el.font_weight(FontWeight::MEDIUM);
            }
            el.child(rendered).into_any_element()
        }
    }
}

/// Renders a Mermaid fenced block natively in GPUI using [`parse_and_layout_mermaid`],
/// painting directional edges/arrowheads on a GPUI `canvas` and placing styled `LayoutNode`
/// cards/pills at deterministic coordinates. Degrades cleanly on malformed syntax.
pub(crate) fn render_mermaid_diagram_card(
    row_ix: usize,
    block_idx: usize,
    source: &str,
    closed: bool,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement {
    render_mermaid_diagram_card_with_id_suffix(
        &format!("r{row_ix}-b{block_idx}"),
        source,
        closed,
        p,
        cx,
    )
}

/// Renders a Mermaid fenced block with a caller-supplied element ID suffix so
/// non-thread surfaces (such as the Artifact Pane preview) never collide with
/// chat row element IDs.
pub(crate) fn render_mermaid_diagram_card_with_id_suffix(
    id_suffix: &str,
    source: &str,
    closed: bool,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let trimmed = source.trim();
    let copy_source = trimmed.to_owned();
    let card_id: SharedString = format!("mermaid-card-{id_suffix}").into();
    let copy_id: SharedString = format!("copy-mermaid-{id_suffix}").into();

    if !closed {
        return render_mermaid_fallback_card(
            card_id,
            copy_id,
            "Mermaid · streaming",
            trimmed,
            copy_source,
            p,
            mono,
        )
        .into_any_element();
    }

    let graph = match parse_and_layout_mermaid(trimmed) {
        Ok(g) => g,
        Err(_) => {
            return render_mermaid_fallback_card(
                card_id,
                copy_id,
                "Mermaid source",
                trimmed,
                copy_source,
                p,
                mono,
            )
            .into_any_element();
        }
    };

    let kind_label = match (graph.kind, graph.direction) {
        (DiagramKind::Flowchart, FlowDirection::TopDown) => "flowchart · TD",
        (DiagramKind::Flowchart, FlowDirection::LeftRight) => "flowchart · LR",
        (DiagramKind::Flowchart, FlowDirection::BottomTop) => "flowchart · BT",
        (DiagramKind::Flowchart, FlowDirection::RightLeft) => "flowchart · RL",
        (DiagramKind::Sequence, _) => "sequenceDiagram",
        (DiagramKind::State, _) => "stateDiagram-v2",
    };
    let stats_label = format!("{} nodes · {} edges", graph.nodes.len(), graph.edges.len());

    let diagram_body = render_mermaid_canvas(&graph, id_suffix, p, &mono);

    v_flex()
        .id(card_id)
        .test_support()
        .aria_label(format!("Mermaid {kind_label} ({stats_label})"))
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(px(32.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .min_w_0()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary)
                                .whitespace_nowrap()
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .whitespace_nowrap()
                                .child(kind_label),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(stats_label),
                        ),
                )
                .child(
                    Button::new(copy_id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("Copy source")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_source.clone()));
                        }),
                ),
        )
        .child(diagram_body)
        .into_any_element()
}

fn render_mermaid_fallback_card(
    card_id: SharedString,
    copy_id: SharedString,
    subtitle: &'static str,
    source: &str,
    copy_source: String,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    v_flex()
        .id(card_id)
        .test_support()
        .aria_label(subtitle)
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .h(px(30.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .gap(px(7.))
                        .items_center()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .child(subtitle),
                        ),
                )
                .child(
                    Button::new(copy_id)
                        .ghost()
                        .xsmall()
                        .icon(IconName::Copy)
                        .label("Copy source")
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_source.clone()));
                        }),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .font_family(mono)
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(p.muted_foreground)
                .child(source.to_owned()),
        )
}

fn render_mermaid_canvas(
    graph: &LayoutGraph,
    id_suffix: &str,
    p: ShalePalette,
    mono: &SharedString,
) -> impl IntoElement + use<> {
    let max_fit_w = 680.0_f32;
    let scale = if graph.width > max_fit_w {
        (max_fit_w / graph.width).clamp(0.76, 1.0)
    } else {
        1.0
    };
    let canvas_w = (graph.width * scale).max(180.0);
    let canvas_h = (graph.height * scale).max(96.0);

    let edges_for_paint = graph.edges.clone();
    let lifelines: Vec<(f32, f32, f32)> = if graph.kind == DiagramKind::Sequence {
        let bottom_y = (graph.height - 14.0).max(40.0);
        graph
            .nodes
            .iter()
            .map(|n| {
                (
                    (n.x + n.w * 0.5) * scale,
                    (n.y + n.h) * scale,
                    bottom_y * scale,
                )
            })
            .collect()
    } else {
        Vec::new()
    };

    let solid_color = p.primary.opacity(0.72);
    let dashed_color = p.muted_foreground.opacity(0.78);
    let lifeline_color = p.border;

    let edge_layer = canvas(
        move |_bounds, _window, _cx| (),
        move |bounds, (), window, _cx| {
            // Paint sequence diagram lifelines underneath messages.
            for &(lx, start_y, end_y) in &lifelines {
                paint_dashed_segment(
                    window,
                    bounds.origin.x + px(lx),
                    bounds.origin.y + px(start_y),
                    bounds.origin.x + px(lx),
                    bounds.origin.y + px(end_y),
                    1.2,
                    lifeline_color,
                );
            }

            // Paint every routed edge polyline + arrowhead.
            for edge in &edges_for_paint {
                if edge.points.len() < 2 {
                    continue;
                }
                let (stroke_w, stroke_color, is_dashed) = match edge.style {
                    EdgeStyle::Thick => (2.2_f32, solid_color, false),
                    EdgeStyle::Solid => (1.5_f32, solid_color, false),
                    EdgeStyle::Open => (1.5_f32, dashed_color, false),
                    EdgeStyle::Dashed | EdgeStyle::Return | EdgeStyle::Async => {
                        (1.4_f32, dashed_color, true)
                    }
                };

                if is_dashed {
                    for seg in edge.points.windows(2) {
                        let a = seg[0];
                        let b = seg[1];
                        paint_dashed_segment(
                            window,
                            bounds.origin.x + px(a.x * scale),
                            bounds.origin.y + px(a.y * scale),
                            bounds.origin.x + px(b.x * scale),
                            bounds.origin.y + px(b.y * scale),
                            stroke_w,
                            stroke_color,
                        );
                    }
                } else {
                    let mut builder = PathBuilder::stroke(px(stroke_w));
                    for (pt_idx, pt) in edge.points.iter().enumerate() {
                        let gp = point(
                            bounds.origin.x + px(pt.x * scale),
                            bounds.origin.y + px(pt.y * scale),
                        );
                        if pt_idx == 0 {
                            builder.move_to(gp);
                        } else {
                            builder.line_to(gp);
                        }
                    }
                    if let Ok(path) = builder.build() {
                        window.paint_path(path, stroke_color);
                    }
                }

                // Directional arrowhead on the terminal segment.
                if edge.style != EdgeStyle::Open
                    && let (Some(prev), Some(tip)) = (
                        edge.points.get(edge.points.len().saturating_sub(2)),
                        edge.points.last(),
                    )
                {
                    paint_arrowhead(
                        window,
                        bounds.origin.x,
                        bounds.origin.y,
                        *prev,
                        *tip,
                        scale,
                        stroke_color,
                    );
                }
            }
        },
    )
    .absolute()
    .inset_0();

    let mut stage = div()
        .relative()
        .w(px(canvas_w))
        .h(px(canvas_h))
        .flex_shrink_0()
        .child(edge_layer);

    // Paint positioned LayoutNode cards/pills.
    for (n_idx, node) in graph.nodes.iter().enumerate() {
        let nx = node.x * scale;
        let ny = node.y * scale;
        let nw = (node.w * scale).max(20.0);
        let nh = (node.h * scale).max(20.0);
        let font_sz = (12.0 * scale).clamp(10.5, 12.5);

        let node_el = match node.shape {
            NodeShape::StateStart => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(nw))
                .h(px(nh))
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(14.)).h(px(14.)).rounded_full().bg(p.primary))
                .into_any_element(),
            NodeShape::StateEnd => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(nw))
                .h(px(nh))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .w(px(18.))
                        .h(px(18.))
                        .rounded_full()
                        .border_2()
                        .border_color(p.primary)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(p.primary)),
                )
                .into_any_element(),
            shape => {
                let (radius, bg, border, is_participant, is_decision) = match shape {
                    NodeShape::Stadium | NodeShape::Circle | NodeShape::DoubleCircle => (
                        px(999.),
                        p.primary.opacity(0.12),
                        p.primary.opacity(0.48),
                        false,
                        false,
                    ),
                    NodeShape::Diamond => (
                        px(10.),
                        p.warning.opacity(0.12),
                        p.warning.opacity(0.50),
                        false,
                        true,
                    ),
                    NodeShape::Rounded => (px(10.), p.elevated, p.input_border, false, false),
                    NodeShape::Participant => {
                        (px(6.), p.elevated, p.primary.opacity(0.45), true, false)
                    }
                    _ => (px(6.), p.elevated, p.input_border, false, false),
                };

                div()
                    .id(SharedString::from(format!(
                        "mermaid-node-{id_suffix}-{n_idx}"
                    )))
                    .absolute()
                    .left(px(nx))
                    .top(px(ny))
                    .w(px(nw))
                    .h(px(nh))
                    .px(px(8.))
                    .rounded(radius)
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .when(is_participant, |this| {
                        this.border_t_2().border_color(p.primary)
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(font_sz))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if is_decision { p.warning } else { p.foreground })
                            .truncate()
                            .child(node.label.clone()),
                    )
                    .into_any_element()
            }
        };

        stage = stage.child(node_el);
    }

    // Paint positioned edge label pills above the edge lines.
    for (e_idx, edge) in graph.edges.iter().enumerate() {
        let Some(label) = edge.label.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(mid) = polyline_midpoint(&edge.points) else {
            continue;
        };
        let est_w = ((label.chars().count() as f32) * 6.4 + 14.0).clamp(28.0, 180.0);
        let pill_h = 18.0_f32;
        let lx = (mid.x * scale - est_w * 0.5).clamp(4.0, (canvas_w - est_w - 4.0).max(4.0));
        let ly = (mid.y * scale - pill_h * 0.5).clamp(4.0, (canvas_h - pill_h - 4.0).max(4.0));

        stage = stage.child(
            div()
                .id(SharedString::from(format!(
                    "mermaid-edge-lbl-{id_suffix}-{e_idx}"
                )))
                .absolute()
                .left(px(lx))
                .top(px(ly))
                .h(px(pill_h))
                .max_w(px(180.))
                .px(px(5.))
                .rounded(px(4.))
                .bg(p.background)
                .border_1()
                .border_color(p.border)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono.clone())
                .text_color(p.muted_foreground)
                .truncate()
                .child(label.to_owned()),
        );
    }

    div()
        .id(SharedString::from(format!("mermaid-scroll-{id_suffix}")))
        .w_full()
        .overflow_x_scroll()
        .p(px(12.))
        .bg(p.surface)
        .flex()
        .justify_center()
        .child(stage)
}

fn polyline_midpoint(points: &[LayoutPoint]) -> Option<LayoutPoint> {
    if points.len() < 2 {
        return points.first().copied();
    }
    let mid_seg = (points.len() - 1) / 2;
    let a = points.get(mid_seg)?;
    let b = points.get(mid_seg + 1)?;
    Some(LayoutPoint::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5))
}

fn paint_dashed_segment(
    window: &mut gpui_kit::Window,
    x0: gpui_kit::Pixels,
    y0: gpui_kit::Pixels,
    x1: gpui_kit::Pixels,
    y1: gpui_kit::Pixels,
    stroke_w: f32,
    color: Hsla,
) {
    let dx = f32::from(x1) - f32::from(x0);
    let dy = f32::from(y1) - f32::from(y0);
    let dist = dx.hypot(dy);
    if dist < 1.0 {
        return;
    }
    let dash = 5.0_f32;
    let gap = 3.5_f32;
    let step = dash + gap;
    let ux = dx / dist;
    let uy = dy / dist;

    let mut pos = 0.0_f32;
    while pos < dist {
        let seg_end = (pos + dash).min(dist);
        let mut builder = PathBuilder::stroke(px(stroke_w));
        builder.move_to(point(
            px(f32::from(x0) + ux * pos),
            px(f32::from(y0) + uy * pos),
        ));
        builder.line_to(point(
            px(f32::from(x0) + ux * seg_end),
            px(f32::from(y0) + uy * seg_end),
        ));
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
        pos += step;
    }
}

fn paint_arrowhead(
    window: &mut gpui_kit::Window,
    origin_x: gpui_kit::Pixels,
    origin_y: gpui_kit::Pixels,
    prev: LayoutPoint,
    tip: LayoutPoint,
    scale: f32,
    color: Hsla,
) {
    let dx = (tip.x - prev.x) * scale;
    let dy = (tip.y - prev.y) * scale;
    let dist = dx.hypot(dy);
    if dist < 1.0 {
        return;
    }
    let ux = dx / dist;
    let uy = dy / dist;
    let head_len = (7.5 * scale).clamp(5.5, 8.5);
    let head_half_w = (4.2 * scale).clamp(3.0, 5.0);

    let tx = f32::from(origin_x) + tip.x * scale;
    let ty = f32::from(origin_y) + tip.y * scale;
    let bx = tx - ux * head_len;
    let by = ty - uy * head_len;
    let px_perp = -uy * head_half_w;
    let py_perp = ux * head_half_w;

    let mut builder = PathBuilder::fill();
    builder.move_to(point(px(tx), px(ty)));
    builder.line_to(point(px(bx + px_perp), px(by + py_perp)));
    builder.line_to(point(px(bx - px_perp), px(by - py_perp)));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}
