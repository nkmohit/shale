//! Two versions of an artifact as a unified or a split diff.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AnyElement, FontWeight, IntoElement, ParentElement as _, SharedString, Styled as _, div,
    prelude::*, px,
};
use shale_core::{DiffLine, SideCell, SideCellKind};

use crate::theme::{ShalePalette, TintedRowColors, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::a11y::AccessibleElementExt as _;

use super::code_view::MAX_VISIBLE_ARTIFACT_LINES;

impl ShaleRootView {
    pub(super) fn render_unified_diff_body(
        &self,
        hunks: &[shale_core::DiffHunk],
        active_hunk_idx: usize,
        p: ShalePalette,
        mono: SharedString,
    ) -> AnyElement {
        let mut container = v_flex()
            .id("artifact-diff-unified-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scrollbar()
            .py(px(6.));

        if hunks.is_empty() {
            return container
                .items_center()
                .justify_center()
                .p(px(24.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.muted_foreground)
                        .child("No differences between revisions."),
                )
                .into_any_element();
        }

        // The pane paints `p.surface` behind the diff, so tinted rows composite over it.
        let active_hunk_colors = p.active_hunk_colors(p.surface);
        let added_colors = p.diff_row_colors(p.success, p.surface);
        let removed_colors = p.diff_row_colors(p.danger, p.surface);

        let mut rendered_lines = 0usize;
        for (hunk_idx, hunk) in hunks.iter().enumerate() {
            let is_active_hunk = hunk_idx == active_hunk_idx.min(hunks.len().saturating_sub(1));
            container = container.child(
                div()
                    .id(SharedString::from(format!(
                        "artifact-hunk-header-{hunk_idx}"
                    )))
                    .a11y_static_text(hunk.header())
                    .test_support()
                    .w_full()
                    .px(px(10.))
                    .py(px(4.))
                    .mt(if hunk_idx == 0 { px(0.) } else { px(6.) })
                    .bg(if is_active_hunk {
                        active_hunk_colors.tint
                    } else {
                        p.muted
                    })
                    .border_y_1()
                    .border_color(if is_active_hunk {
                        p.primary.opacity(0.45)
                    } else {
                        p.border_subtle
                    })
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if is_active_hunk {
                        active_hunk_colors.accent_text
                    } else {
                        p.muted_foreground
                    })
                    .child(hunk.header()),
            );

            for line in &hunk.lines {
                if rendered_lines >= MAX_VISIBLE_ARTIFACT_LINES {
                    break;
                }
                rendered_lines += 1;

                let tinted = match line {
                    DiffLine::Added { .. } => Some(added_colors),
                    DiffLine::Removed { .. } => Some(removed_colors),
                    DiffLine::Equal { .. } => None,
                };
                let (row_bg, line_no_color, marker_color, text_color) = match tinted {
                    Some(c) => (c.tint, c.muted_text, c.accent_text, p.foreground),
                    None => (
                        gpui_kit::transparent_black(),
                        p.tertiary,
                        p.tertiary,
                        p.muted_foreground,
                    ),
                };

                let old_str = line.old_line().map(|n| n.to_string()).unwrap_or_default();
                let new_str = line.new_line().map(|n| n.to_string()).unwrap_or_default();

                container = container.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .px(px(8.))
                        .py(px(1.))
                        .gap(px(6.))
                        .bg(row_bg)
                        .font_family(mono.clone())
                        .text_size(px(11.5))
                        .line_height(px(18.))
                        .child(
                            div()
                                .w(px(30.))
                                .flex_shrink_0()
                                .text_right()
                                .font_features(tabular_mono_features())
                                .text_color(line_no_color)
                                .child(old_str),
                        )
                        .child(
                            div()
                                .w(px(30.))
                                .flex_shrink_0()
                                .text_right()
                                .font_features(tabular_mono_features())
                                .text_color(line_no_color)
                                .child(new_str),
                        )
                        .child(
                            div()
                                .w(px(12.))
                                .flex_shrink_0()
                                .text_center()
                                .font_weight(FontWeight::BOLD)
                                .text_color(marker_color)
                                .child(line.marker().to_string()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(text_color)
                                .whitespace_normal()
                                .child(line.content().to_owned()),
                        ),
                );
            }
        }

        container.into_any_element()
    }

    pub(super) fn render_split_diff_body(
        &self,
        hunks: &[shale_core::SideBySideHunk],
        active_hunk_idx: usize,
        p: ShalePalette,
        mono: SharedString,
    ) -> AnyElement {
        let mut container = v_flex()
            .id("artifact-diff-split-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scrollbar()
            .py(px(6.));

        if hunks.is_empty() {
            return container
                .items_center()
                .justify_center()
                .p(px(24.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(p.muted_foreground)
                        .child("No differences between revisions."),
                )
                .into_any_element();
        }

        // The pane paints `p.surface` behind the diff, so tinted rows composite over it.
        let active_hunk_colors = p.active_hunk_colors(p.surface);
        let added_colors = p.diff_row_colors(p.success, p.surface);
        let removed_colors = p.diff_row_colors(p.danger, p.surface);

        let mut rendered_rows = 0usize;
        for (hunk_idx, hunk) in hunks.iter().enumerate() {
            let is_active_hunk = hunk_idx == active_hunk_idx.min(hunks.len().saturating_sub(1));
            container = container.child(
                div()
                    .w_full()
                    .px(px(10.))
                    .py(px(4.))
                    .mt(if hunk_idx == 0 { px(0.) } else { px(6.) })
                    .bg(if is_active_hunk {
                        active_hunk_colors.tint
                    } else {
                        p.muted
                    })
                    .border_y_1()
                    .border_color(if is_active_hunk {
                        p.primary.opacity(0.45)
                    } else {
                        p.border_subtle
                    })
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .text_color(if is_active_hunk {
                        active_hunk_colors.accent_text
                    } else {
                        p.muted_foreground
                    })
                    .child(hunk.header()),
            );

            for row in &hunk.rows {
                if rendered_rows >= MAX_VISIBLE_ARTIFACT_LINES {
                    break;
                }
                rendered_rows += 1;

                container = container.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_stretch()
                        .child(render_split_cell(
                            row.left.as_ref(),
                            true,
                            added_colors,
                            removed_colors,
                            p,
                            mono.clone(),
                        ))
                        .child(render_split_cell(
                            row.right.as_ref(),
                            false,
                            added_colors,
                            removed_colors,
                            p,
                            mono.clone(),
                        )),
                );
            }
        }

        container.into_any_element()
    }
}

fn render_split_cell(
    cell: Option<&SideCell>,
    is_left: bool,
    added_colors: TintedRowColors,
    removed_colors: TintedRowColors,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    let (bg, marker, marker_color, line_no, line_no_color, text, text_color) = match cell {
        Some(c) => {
            let (marker, tinted) = match c.kind {
                SideCellKind::Added => ("+", Some(added_colors)),
                SideCellKind::Removed => ("-", Some(removed_colors)),
                SideCellKind::Equal => (" ", None),
            };
            let (bg, line_no_color, marker_color, text_color) = match tinted {
                Some(t) => (t.tint, t.muted_text, t.accent_text, p.foreground),
                None => (
                    gpui_kit::transparent_black(),
                    p.tertiary,
                    p.tertiary,
                    p.muted_foreground,
                ),
            };
            (
                bg,
                marker,
                marker_color,
                c.line_number.to_string(),
                line_no_color,
                c.content.clone(),
                text_color,
            )
        }
        None => (
            p.muted.opacity(0.45),
            " ",
            p.tertiary,
            String::new(),
            p.tertiary,
            String::new(),
            p.tertiary,
        ),
    };

    let mut el = h_flex()
        .w_1_2()
        .min_w_0()
        .px(px(6.))
        .py(px(1.))
        .gap(px(4.))
        .bg(bg)
        .font_family(mono)
        .text_size(px(11.))
        .line_height(px(17.));

    if is_left {
        el = el.border_r_1().border_color(p.border_subtle);
    }

    el.child(
        div()
            .w(px(26.))
            .flex_shrink_0()
            .text_right()
            .font_features(tabular_mono_features())
            .text_color(line_no_color)
            .child(line_no),
    )
    .child(
        div()
            .w(px(10.))
            .flex_shrink_0()
            .text_center()
            .font_weight(FontWeight::BOLD)
            .text_color(marker_color)
            .child(marker),
    )
    .child(
        div()
            .flex_1()
            .min_w_0()
            .text_color(text_color)
            .whitespace_normal()
            .child(text),
    )
}
