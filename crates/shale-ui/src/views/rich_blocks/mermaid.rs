//! Draws Mermaid diagrams, and their source when a diagram cannot be drawn.

use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, FontWeight, Hsla, IntoElement, ParentElement as _, PathBuilder,
    ScrollHandle, SharedString, Styled as _, Window, canvas, div, point, prelude::*, px,
};
use shale_core::mermaid::{
    DiagramKind, EdgeStyle, FlowDirection, LayoutGraph, LayoutPoint, NodeShape,
};

use crate::theme::{ShalePalette, UiFontScale, count_label, tabular_mono_features};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::BlockProgress;
use super::cache::cached_parse_and_layout_mermaid;
use super::math::render_unterminated_source;

/// Minimum readable scale factor for Mermaid diagrams so node labels stay crisp
/// (`>= 10.5px`) rather than shrinking to illegible truncated text.
pub(crate) const MERMAID_MIN_READABLE_SCALE: f32 = 0.76;
/// Fallback target fit width when no narrower viewport width is supplied.
const MERMAID_DEFAULT_MAX_FIT_WIDTH: f32 = 680.0;
/// Horizontal padding inside the Mermaid scroll viewport on each side of the canvas.
pub(super) const MERMAID_CANVAS_PAD_X: f32 = 12.0;
/// Top padding inside the Mermaid scroll viewport.
const MERMAID_CANVAS_PAD_TOP: f32 = 12.0;
/// Bottom padding inside the Mermaid scroll viewport (leaves room for the horizontal scrollbar).
const MERMAID_CANVAS_PAD_BOTTOM: f32 = 16.0;

/// Computed rendering geometry for a laid-out Mermaid diagram inside its card viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MermaidCanvasMetrics {
    /// Applied scale factor in `[MERMAID_MIN_READABLE_SCALE, 1.0]`.
    pub(crate) scale: f32,
    /// Rendered stage width in logical pixels.
    pub(crate) canvas_w: f32,
    /// Rendered stage height in logical pixels.
    pub(crate) canvas_h: f32,
    /// True when the scaled canvas exceeds the viewport's inner width and requires
    /// horizontal scrolling.
    pub(crate) needs_horizontal_scroll: bool,
}

/// Computes the readable scale factor, stage dimensions, and horizontal-overflow flag
/// for a Mermaid [`LayoutGraph`] inside a card of `available_width` inner pixels.
#[must_use]
pub(crate) fn compute_mermaid_canvas_metrics(
    graph_width: f32,
    graph_height: f32,
    available_width: Option<f32>,
) -> MermaidCanvasMetrics {
    let target_fit_w = available_width
        .filter(|w| w.is_finite() && *w > 0.0)
        .map(|w| (w - MERMAID_CANVAS_PAD_X * 2.0).max(180.0))
        .unwrap_or(MERMAID_DEFAULT_MAX_FIT_WIDTH);
    let scale = if graph_width > target_fit_w {
        (target_fit_w / graph_width).clamp(MERMAID_MIN_READABLE_SCALE, 1.0)
    } else {
        1.0
    };
    let canvas_w = (graph_width * scale).max(180.0);
    let canvas_h = (graph_height * scale).max(96.0);
    let needs_horizontal_scroll = canvas_w > target_fit_w + 0.5;
    MermaidCanvasMetrics {
        scale,
        canvas_w,
        canvas_h,
        needs_horizontal_scroll,
    }
}

/// Renders a Mermaid fenced block natively in GPUI using [`parse_and_layout_mermaid`],
/// painting directional edges/arrowheads on a GPUI `canvas` and placing styled `LayoutNode`
/// cards/pills at deterministic coordinates. Degrades cleanly on malformed syntax.
/// An unterminated block draws whatever part of the diagram arrived, with its source below.
///
/// The caller supplies an element ID suffix so non-thread surfaces (such as the Artifact Pane
/// preview and Arena columns) never collide with chat row element IDs.
pub(crate) fn render_mermaid_diagram_card_with_id_suffix(
    id_suffix: &str,
    source: &str,
    progress: BlockProgress,
    available_width: Option<f32>,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let trimmed = source.trim();
    let copy_source = trimmed.to_owned();
    let card_id: SharedString = format!("mermaid-card-{id_suffix}").into();
    let copy_id: SharedString = format!("copy-mermaid-{id_suffix}").into();

    let label_suffix = progress.label_suffix();

    if progress == BlockProgress::Streaming {
        return render_mermaid_fallback_card(
            card_id,
            copy_id,
            format!("Mermaid{label_suffix}").into(),
            trimmed,
            copy_source,
            p,
            cx,
        )
        .into_any_element();
    }

    let Some(graph) = cached_parse_and_layout_mermaid(trimmed) else {
        let subtitle = if progress == BlockProgress::Closed {
            SharedString::new_static("Mermaid source")
        } else {
            format!("Mermaid{label_suffix}").into()
        };
        return render_mermaid_fallback_card(
            card_id,
            copy_id,
            subtitle,
            trimmed,
            copy_source,
            p,
            cx,
        )
        .into_any_element();
    };

    let kind_label = match (graph.kind, graph.direction) {
        (DiagramKind::Flowchart, FlowDirection::TopDown) => "flowchart · TD",
        (DiagramKind::Flowchart, FlowDirection::LeftRight) => "flowchart · LR",
        (DiagramKind::Flowchart, FlowDirection::BottomTop) => "flowchart · BT",
        (DiagramKind::Flowchart, FlowDirection::RightLeft) => "flowchart · RL",
        (DiagramKind::Sequence, _) => "sequenceDiagram",
        (DiagramKind::State, _) => "stateDiagram-v2",
    };
    let mut stats_label = format!(
        "{} · {}",
        count_label(graph.nodes.len() as u64, "node", "nodes"),
        count_label(graph.edges.len() as u64, "edge", "edges"),
    );
    if !graph.groups.is_empty() {
        use std::fmt::Write as _;
        let _ = write!(
            stats_label,
            " · {}",
            count_label(graph.groups.len() as u64, "group", "groups"),
        );
    }
    stats_label.push_str(label_suffix);
    let metrics = compute_mermaid_canvas_metrics(graph.width, graph.height, available_width);
    let scroll_hint_id: SharedString = format!("mermaid-scroll-hint-{id_suffix}").into();

    let diagram_body = render_mermaid_canvas(graph, metrics, id_suffix, p, &mono);
    let mono_hint = mono.clone();
    let unterminated_source = (progress == BlockProgress::Unterminated).then(|| {
        render_unterminated_source(&format!("mermaid-{id_suffix}"), trimmed, p, ui, &mono)
    });

    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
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
                .min_h(ui.px(32.))
                .px(px(12.))
                .py(px(4.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .min_w_0()
                        .flex_wrap()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary_on_tint)
                                .whitespace_nowrap()
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .whitespace_nowrap()
                                .child(kind_label),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(stats_label),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .items_center()
                        .flex_shrink_0()
                        .when(metrics.needs_horizontal_scroll, |this| {
                            this.child(
                                div()
                                    .id(scroll_hint_id)
                                    .test_support()
                                    .a11y_static_text("Scroll horizontally to view full diagram")
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.elevated)
                                    .border_1()
                                    .border_color(p.border_subtle)
                                    .text_size(ui.px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono_hint)
                                    .text_color(p.muted_foreground)
                                    .whitespace_nowrap()
                                    .child("Scroll →"),
                            )
                        })
                        .child(
                            Button::new(copy_id)
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label("Copy source")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_source.clone(),
                                    ));
                                }),
                        ),
                ),
        )
        .child(diagram_body)
        .children(unterminated_source)
        .into_any_element()
}

fn render_mermaid_fallback_card(
    card_id: SharedString,
    copy_id: SharedString,
    subtitle: SharedString,
    source: &str,
    copy_source: String,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(subtitle.clone())
        .w_full()
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .overflow_hidden()
        .child(
            h_flex()
                .min_h(ui.px(30.))
                .px(px(12.))
                .py(px(4.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border_subtle)
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(8.))
                .child(
                    h_flex()
                        .gap(px(7.))
                        .items_center()
                        .min_w_0()
                        .flex_wrap()
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.elevated)
                                .border_1()
                                .border_color(p.border)
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.muted_foreground)
                                .whitespace_nowrap()
                                .child("Mermaid"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_family(mono.clone())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(subtitle),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(copy_id)
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Copy source")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy_source.clone(),
                                ));
                            }),
                    ),
                ),
        )
        .child(
            div()
                .w_full()
                .px(px(14.))
                .py(px(10.))
                .font_family(mono)
                .text_size(ui.px(12.))
                .line_height(ui.px(18.))
                .text_color(p.muted_foreground)
                .child(source.to_owned()),
        )
}

/// Horizontal scroll viewport for Mermaid diagrams that centers diagrams that fit while
/// left-aligning wider diagrams at `scroll_offset.x = 0` with an always-visible horizontal
/// scrollbar whenever overflow is present.
struct MermaidScrollViewport {
    scroll_id: SharedString,
    pub(super) surface: Hsla,
    stage: AnyElement,
}

impl IntoElement for MermaidScrollViewport {
    type Element = gpui_kit::ViewElement<Self>;

    fn into_element(self) -> Self::Element {
        gpui_kit::ViewElement::new(self)
    }
}

impl gpui_kit::RenderOnce for MermaidScrollViewport {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll_handle = window
            .use_keyed_state(self.scroll_id.clone(), cx, |_, _| ScrollHandle::default())
            .read(cx)
            .clone();
        let area_id: SharedString = format!("{}-area", self.scroll_id).into();
        let content_id: SharedString = format!("{}-content", self.scroll_id).into();
        let scrollbar_id: SharedString = format!("{}-scrollbar", self.scroll_id).into();

        // Safe horizontal centering:
        // Applying `justify_center()` directly on an `overflow_x_scroll()` container causes
        // Flexbox/Taffy to place oversized children at negative X offsets, cropping both the
        // start and end nodes on initial paint and making the left edge unreachable because
        // GPUI clamps `scroll_offset.x <= 0`.
        //
        // Placing a `flex_none().w_auto().min_w_full()` wrapper inside a start-aligned
        // horizontal scroll area centers diagrams that fit while starting wider diagrams
        // flush at the left padding edge so the entry node is completely visible and
        // horizontal scrolling reaches the end node.
        div()
            .id(self.scroll_id)
            .test_support()
            .relative()
            .w_full()
            .min_w_0()
            .bg(self.surface)
            .overflow_hidden()
            .child(
                div()
                    .id(area_id)
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .overflow_x_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(&scroll_handle)
                    .child(
                        div()
                            .id(content_id)
                            .flex_none()
                            .w_auto()
                            .min_w_full()
                            .px(px(MERMAID_CANVAS_PAD_X))
                            .pt(px(MERMAID_CANVAS_PAD_TOP))
                            .pb(px(MERMAID_CANVAS_PAD_BOTTOM))
                            .flex()
                            .justify_center()
                            .child(self.stage),
                    ),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::horizontal(&scroll_handle)
                        .id(scrollbar_id)
                        .mode(ScrollbarMode::Always)
                        .viewport_from_layout(),
                ),
            )
    }
}

fn render_mermaid_canvas(
    graph: Arc<LayoutGraph>,
    metrics: MermaidCanvasMetrics,
    id_suffix: &str,
    p: ShalePalette,
    mono: &SharedString,
) -> impl IntoElement + use<> {
    let scale = metrics.scale;
    let canvas_w = metrics.canvas_w;
    let canvas_h = metrics.canvas_h;

    let graph_for_paint = Arc::clone(&graph);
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
            for edge in &graph_for_paint.edges {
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
        .flex_shrink_0();

    // Paint subgraph / composite-state containers underneath the edges, outermost first.
    for (g_idx, group) in graph.groups.iter().enumerate() {
        let title: SharedString = group.title.as_str().into();
        stage = stage.child(
            div()
                .id(SharedString::from(format!(
                    "mermaid-group-{id_suffix}-{g_idx}"
                )))
                .test_support()
                .a11y_static_text(title.clone())
                .absolute()
                .left(px(group.x * scale))
                .top(px(group.y * scale))
                .w(px(group.w * scale))
                .h(px(group.h * scale))
                .px(px(10. * scale))
                .pt(px(6. * scale))
                .rounded(px(8.))
                .bg(p.muted.opacity(0.45))
                .border_1()
                .border_color(p.border)
                .overflow_hidden()
                .child(
                    div()
                        .w_full()
                        .text_size(px((11.5 * scale).clamp(10.0, 11.5)))
                        .line_height(px(16. * scale))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.muted_foreground)
                        .truncate()
                        .child(title),
                ),
        );
    }
    stage = stage.child(edge_layer);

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
                .test_support()
                .a11y_static_text("Start state")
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
                .test_support()
                .a11y_static_text("End state")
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
            // The bar keeps its laid-out thickness, which is below the minimum card size.
            NodeShape::StateFork => div()
                .id(SharedString::from(format!(
                    "mermaid-node-{id_suffix}-{n_idx}"
                )))
                .test_support()
                .a11y_static_text(node.label.clone())
                .absolute()
                .left(px(nx))
                .top(px(ny))
                .w(px(node.w * scale))
                .h(px(node.h * scale))
                .rounded(px(2.))
                .bg(p.primary)
                .into_any_element(),
            shape => {
                let label: SharedString = node.label.as_str().into();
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
                        p.warning_tint(0.12),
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
                    .test_support()
                    .a11y_static_text(label.clone())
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
                            .text_color(if is_decision {
                                p.warning_on_tint
                            } else {
                                p.foreground
                            })
                            .truncate()
                            .child(label),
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

    MermaidScrollViewport {
        scroll_id: SharedString::from(format!("mermaid-scroll-{id_suffix}")),
        surface: p.surface,
        stage: stage.into_any_element(),
    }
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
