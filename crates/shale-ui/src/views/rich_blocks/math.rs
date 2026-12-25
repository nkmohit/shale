//! Draws formulas.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, FontWeight, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::math::{AccentKind, MathNode, MathSpace, MathStyle, MatrixStyle};

use crate::theme::{ShalePalette, UiFontScale, tabular_mono_features};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::cache::cached_parse_latex_detailed;
use super::{BlockProgress, looks_like_partial_formula};

/// Maximum recursion depth when translating a [`MathNode`] AST into nested GPUI boxes.
const MAX_MATH_RENDER_DEPTH: usize = 16;

/// Renders a display LaTeX math block inside a centered hairline card with `Math` badge,
/// a `Copy LaTeX` action, and a caller-supplied element ID suffix so non-thread surfaces
/// (such as Arena columns) never collide with chat row element IDs. An unterminated block
/// always shows its source, and is typeset above it only when it still looks like a formula.
pub(super) fn render_math_display_card_with_id_suffix(
    id_suffix: &str,
    source: &str,
    progress: BlockProgress,
    p: ShalePalette,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono = cx.theme().mono_font_family.clone();
    let ui = UiFontScale::from_app(cx);
    let trimmed = source.trim();
    let copy_latex = trimmed.to_owned();

    let typeset = match progress {
        BlockProgress::Closed => true,
        BlockProgress::Streaming => false,
        BlockProgress::Unterminated => looks_like_partial_formula(trimmed),
    };
    let parsed = typeset.then(|| cached_parse_latex_detailed(trimmed));
    let label_suffix = progress.label_suffix();
    let formula_text = match &parsed {
        Some(pm) => pm.unicode_label.clone(),
        None => SharedString::from(trimmed.to_owned()),
    };

    let card_id: SharedString = format!("math-card-{id_suffix}").into();
    let copy_id: SharedString = format!("copy-latex-{id_suffix}").into();
    let unterminated_source = (typeset && progress == BlockProgress::Unterminated)
        .then(|| render_unterminated_source(&format!("math-{id_suffix}"), trimmed, p, ui, &mono));

    let body = if let Some(pm) = parsed {
        if pm.parsed.ast.is_empty() {
            div()
                .mx_auto()
                .text_size(ui.px(13.))
                .font_family(mono.clone())
                .text_color(p.muted_foreground)
                .child(trimmed.to_owned())
                .into_any_element()
        } else {
            // Auto margins center a formula that fits and, unlike `justify_center`, keep the start
            // of an enlarged one reachable by scrolling.
            div()
                .mx_auto()
                .flex_shrink_0()
                .child(render_math_node(&pm.parsed.ast, 0, p, ui, &mono, false))
                .into_any_element()
        }
    } else {
        div()
            .w_full()
            .text_size(ui.px(12.5))
            .font_family(mono.clone())
            .text_color(p.muted_foreground)
            .child(trimmed.to_owned())
            .into_any_element()
    };

    v_flex()
        .id(card_id)
        .role(AccessRole::Group)
        .test_support()
        .aria_label(format!("Math formula{label_suffix}"))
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
                                .bg(p.primary.opacity(0.14))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .text_size(ui.px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(mono.clone())
                                .text_color(p.primary_on_tint)
                                .whitespace_nowrap()
                                .child("Math"),
                        )
                        .child(
                            div()
                                .text_size(ui.px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono)
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .child(format!("LaTeX{label_suffix}")),
                        ),
                )
                .child(
                    div().flex_shrink_0().child(
                        Button::new(copy_id)
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Copy LaTeX")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    copy_latex.clone(),
                                ));
                            }),
                    ),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("math-scroll-{id_suffix}")))
                .test_support()
                .a11y_static_text(formula_text)
                .w_full()
                .overflow_x_scroll()
                .px(px(20.))
                .py(px(18.))
                .flex()
                .items_center()
                .child(body),
        )
        .children(unterminated_source)
}

/// Shows the whole source of an unterminated block below its best-effort render.
///
/// Such a block runs to the end of the message, so it can hold ordinary text that the math
/// or Mermaid parser skips or distorts. The source keeps all of it readable.
pub(super) fn render_unterminated_source(
    id_suffix: &str,
    source: &str,
    p: ShalePalette,
    ui: UiFontScale,
    mono: &SharedString,
) -> impl IntoElement + use<> {
    let source = SharedString::from(source.to_owned());
    div()
        .id(SharedString::from(format!("source-{id_suffix}")))
        .test_support()
        .a11y_static_text(source.clone())
        .w_full()
        .px(px(14.))
        .py(px(10.))
        .border_t_1()
        .border_color(p.border_subtle)
        .font_family(mono.clone())
        .text_size(ui.px(12.))
        .line_height(ui.px(18.))
        .text_color(p.muted_foreground)
        .child(source)
}

/// Translates a [`MathNode`] AST into crisp nested GPUI flex/box primitives with real
/// stacked fractions, radical overbars, script offsets, and delimited matrices.
fn render_math_node(
    node: &MathNode,
    depth: usize,
    p: ShalePalette,
    ui: UiFontScale,
    mono: &SharedString,
    compact: bool,
) -> AnyElement {
    let base_px = if compact { 13.0 } else { 17.0 };
    let script_px = if compact { 10.5 } else { 12.0 };

    if depth >= MAX_MATH_RENDER_DEPTH {
        return div()
            .text_size(ui.px(base_px))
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
                row = row.child(render_math_node(item, depth + 1, p, ui, mono, compact));
            }
            row.into_any_element()
        }
        MathNode::Number(n) => div()
            .text_size(ui.px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .font_features(tabular_mono_features())
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(n.clone())
            .into_any_element(),
        MathNode::Identifier(ident) => div()
            .text_size(ui.px(base_px))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.foreground)
            .whitespace_nowrap()
            .child(ident.clone())
            .into_any_element(),
        MathNode::Operator(op) => {
            let is_big_op = matches!(
                op.as_str(),
                "∑" | "∫"
                    | "∏"
                    | "∮"
                    | "∬"
                    | "∭"
                    | "⨁"
                    | "⨂"
                    | "⨀"
                    | "⨄"
                    | "⨆"
                    | "⋁"
                    | "⋀"
            );
            let is_rel = node.is_spaced_operator();
            div()
                .px(px(if is_rel { 4. } else { 1. }))
                .text_size(ui.px(if is_big_op { base_px + 5.0 } else { base_px }))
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
            .text_size(ui.px(base_px - 1.5))
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(t.clone())
            .into_any_element(),
        MathNode::Tag(tag) => div()
            .pl(px(16.))
            .text_size(ui.px(base_px - 1.5))
            .text_color(p.muted_foreground)
            .whitespace_nowrap()
            .child(tag.clone())
            .into_any_element(),
        MathNode::Boxed(body) => div()
            .flex_shrink_0()
            .mx(px(4.))
            .px(px(6.))
            .py(px(3.))
            .rounded(px(3.))
            .border_1()
            .border_color(p.foreground.opacity(0.75))
            .child(render_math_node(body, depth + 1, p, ui, mono, compact))
            .into_any_element(),
        MathNode::Stacked { base, over, under } => {
            // Both label slots are always reserved so that the base stays level with the
            // rest of the row, which is centered vertically.
            let label_slot = |label: &Option<Box<MathNode>>| {
                h_flex()
                    .h(ui.px(script_px + 3.0))
                    .items_center()
                    .justify_center()
                    .text_size(ui.px(script_px))
                    .line_height(ui.px(script_px + 3.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .when_some(label.as_ref(), |this, label| {
                        this.child(label.render_unicode())
                    })
            };
            v_flex()
                .items_center()
                .flex_shrink_0()
                .px(px(2.))
                .child(label_slot(over))
                .child(render_math_node(base, depth + 1, p, ui, mono, compact))
                .child(label_slot(under))
                .into_any_element()
        }
        MathNode::RawFallback(raw) => div()
            .px(px(4.))
            .text_size(ui.px(base_px - 2.0))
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
            div().w(ui.px(w)).flex_shrink_0().into_any_element()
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
            .child(div().px(px(3.)).child(render_math_node(
                numerator,
                depth + 1,
                p,
                ui,
                mono,
                true,
            )))
            .child(
                div()
                    .w_full()
                    .min_w(px(18.))
                    .h(px(1.25))
                    .bg(p.foreground.opacity(0.75)),
            )
            .child(div().px(px(3.)).child(render_math_node(
                denominator,
                depth + 1,
                p,
                ui,
                mono,
                true,
            )))
            .into_any_element(),
        MathNode::Radical { index, radicand } => h_flex()
            .items_center()
            .flex_shrink_0()
            .when_some(index.as_ref(), |this, idx| {
                this.child(
                    div()
                        .pb(ui.px(9.))
                        .text_size(ui.px(script_px))
                        .text_color(p.muted_foreground)
                        .child(idx.render_unicode()),
                )
            })
            .child(
                div()
                    .text_size(ui.px(base_px + 2.0))
                    .text_color(p.primary)
                    .child("√"),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(p.foreground.opacity(0.70))
                    .pt(px(1.))
                    .px(px(3.))
                    .child(render_math_node(radicand, depth + 1, p, ui, mono, compact)),
            )
            .into_any_element(),
        MathNode::Superscript { base, sup } => h_flex()
            .items_start()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                div()
                    .mt(ui.px(-3.))
                    .text_size(ui.px(script_px))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .child(sup.render_unicode()),
            )
            .into_any_element(),
        MathNode::Subscript { base, sub } => h_flex()
            .items_end()
            .flex_shrink_0()
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                div()
                    .mb(ui.px(-3.))
                    .text_size(ui.px(script_px))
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
            .child(render_math_node(base, depth + 1, p, ui, mono, compact))
            .child(
                v_flex()
                    .justify_between()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(ui.px(script_px - 1.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(sup.render_unicode()),
                    )
                    .child(
                        div()
                            .text_size(ui.px(script_px - 1.0))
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
                            .text_size(ui.px(delim_px))
                            .font_weight(if is_tall {
                                FontWeight::LIGHT
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(p.muted_foreground)
                            .child(left.clone()),
                    )
                })
                .child(render_math_node(body, depth + 1, p, ui, mono, compact))
                .when(!right.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(ui.px(delim_px))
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
        MathNode::Accent {
            kind: kind @ (AccentKind::Overbrace | AccentKind::Underbrace),
            body,
        } => {
            // A flat bracket spans the body at any width. The opposite side reserves the same
            // height to keep the body level with the rest of the row.
            let bracket = || {
                div()
                    .w_full()
                    .h(px(5.))
                    .border_l_1()
                    .border_r_1()
                    .border_color(p.foreground.opacity(0.75))
            };
            let spacer = || div().h(px(5.));
            let is_over = *kind == AccentKind::Overbrace;
            v_flex()
                .items_center()
                .flex_shrink_0()
                .gap(px(2.))
                .child(if is_over {
                    bracket().border_t_1()
                } else {
                    spacer()
                })
                .child(render_math_node(body, depth + 1, p, ui, mono, compact))
                .child(if is_over {
                    spacer()
                } else {
                    bracket().border_b_1()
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
                .text_size(ui.px(base_px))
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
                    r_el = r_el.child(render_math_node(cell, depth + 1, p, ui, mono, true));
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
                .text_size(ui.px(base_px))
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
