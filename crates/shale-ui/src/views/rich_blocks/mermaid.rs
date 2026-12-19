//! Native GPUI Mermaid vector diagram renderer (`flowchart`, `sequenceDiagram`, `stateDiagram-v2`).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClipboardItem, FontWeight, Hsla, IntoElement, ParentElement as _, PathBuilder,
    SharedString, Styled as _, canvas, div, point, prelude::*, px,
};
use shale_core::mermaid::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, LayoutPoint, NodeShape,
    parse_and_layout_mermaid,
};

use crate::theme::{ShalePalette, tabular_mono_features};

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
