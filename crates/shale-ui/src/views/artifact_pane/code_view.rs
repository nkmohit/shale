//! The code of an artifact, line by line.

use std::ops::Range;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Copy as CopySelection;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    AnyElement, ClickEvent, Context, KeyDownEvent, ListHorizontalSizingBehavior, ListState,
    ParentElement as _, Pixels, SharedString, Styled as _, StyledText, Window, div, list,
    prelude::*, px, uniform_list,
};
use shale_core::{ArtifactKind, ArtifactRevision};

use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, count_label, format_number, tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::highlight::{SelectedLineColors, highlight_code_line};

/// Maximum lines exposed in Code/Diff views to keep indexing and diff layout
/// bounded even for very large pasted files.
pub(super) const MAX_VISIBLE_ARTIFACT_LINES: usize = 2_000;

/// Uniform row height (in pixels) for each monospace code line in the virtualized
/// Artifact Pane code viewer (`18px` line height + `2px` vertical padding).
const ARTIFACT_CODE_LINE_HEIGHT_PX: f32 = 20.0;

/// Monospace font size (in pixels) used for code lines in the Artifact Pane.
pub(super) const ARTIFACT_CODE_FONT_SIZE_PX: f32 = 12.0;

/// Space (in pixels) kept free along the right and bottom edges of the code viewer, as wide
/// as a scrollbar track, so the scrollbars never cover the end of a line or the last line.
const ARTIFACT_CODE_SCROLLBAR_GUTTER_PX: f32 = 16.0;

/// Distance (in pixels) that one press of the left or right arrow key scrolls code sideways.
pub(super) const ARTIFACT_CODE_KEY_SCROLL_STEP_PX: f32 = 40.0;

impl ShaleRootView {
    /// Renders the source of `rev`, building only the visible rows.
    ///
    /// Code keeps one row height and scrolls sideways, as in a code editor. Plain text and
    /// Markdown wrap at the pane edge, so their rows differ in height.
    pub(super) fn render_code_body(
        &self,
        rev: ArtifactRevision,
        selected_range: Option<(usize, usize)>,
        p: ShalePalette,
        mono: SharedString,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let wrap = wraps_long_lines(&rev);
        let lang: SharedString = rev.language.unwrap_or_default().into();
        let mut cache = self.artifact_code_layout_cache.borrow_mut();
        let (content, line_ranges, total, widest_idx) =
            cache.resolve(rev.content, wrap, &mono, p.foreground, window);
        let shown = line_ranges.len();

        let row_style = CodeRowStyle {
            wrap,
            gutter_width: px(if total >= 1000 { 46.0 } else { 36.0 }),
            shown,
            selected_range,
            selected_colors: selected_range.map(|_| SelectedLineColors::derive(p)),
            palette: p,
            mono,
        };

        let (list_el, scrollbar) = if wrap {
            let list_state = self.artifact_text_list_state.clone();
            if cache.take_text_list_stale() || list_state.item_count() != shown {
                sync_text_list_state(&list_state, shown);
            }
            let rows = list(
                list_state.clone(),
                cx.processor(move |_this, idx: usize, _window, cx| {
                    let text = line_ranges
                        .get(idx)
                        .and_then(|range| content.get(range.clone()))
                        .unwrap_or("");
                    let styled =
                        highlight_code_line(text, lang.as_ref(), p, row_style.line_colors(idx + 1));
                    row_style.render(idx + 1, text, styled, cx)
                }),
            )
            .size_full()
            .py(px(6.));
            (
                div()
                    .id("artifact-code-scroll")
                    .test_support()
                    .size_full()
                    .child(rows)
                    .into_any_element(),
                Scrollbar::vertical(&list_state),
            )
        } else {
            // `uniform_list` builds the widest line twice per frame to measure it, and again
            // when it is visible, so its highlighting must not be computed each time.
            let widest_line = cache.highlighted_widest_line(&lang, p);
            let rows = uniform_list(
                "artifact-code-scroll",
                shown,
                cx.processor(move |_this, range: Range<usize>, _window, cx| {
                    range
                        .filter_map(|idx| {
                            let text = content.get(line_ranges.get(idx)?.clone()).unwrap_or("");
                            let colors = row_style.line_colors(idx + 1);
                            let styled = if idx == widest_idx {
                                widest_line.to_styled_text(colors)
                            } else {
                                highlight_code_line(text, lang.as_ref(), p, colors)
                            };
                            Some(row_style.render(idx + 1, text, styled, cx))
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .size_full()
            .pt(px(6.))
            .pb(px(ARTIFACT_CODE_SCROLLBAR_GUTTER_PX))
            .track_scroll(&self.artifact_code_scroll_handle)
            .with_width_from_item(Some(widest_idx))
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .test_support();
            (
                rows.into_any_element(),
                // Always shown, because nothing else tells that a line continues.
                Scrollbar::new(&self.artifact_code_scroll_handle).mode(ScrollbarMode::Always),
            )
        };

        let scroll_area = div()
            .id("artifact-code-list")
            .role(AccessRole::ListBox)
            .aria_label("Source lines")
            .test_support()
            .key_context("ArtifactCode")
            .track_focus(&self.artifact_code_focus)
            // The pane clips the focus shadow, so the border inside it carries the focus color.
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .shale_focus_ring(p)
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                if !this.copy_selected_artifact_lines(cx) {
                    cx.propagate();
                }
            }))
            .when(!wrap, |area| {
                area.on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if this.scroll_artifact_code_sideways(event) {
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
            })
            .relative()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(list_el)
            .child(
                div().absolute().inset_0().child(
                    scrollbar
                        .id("artifact-code-scrollbar")
                        .viewport_from_layout(),
                ),
            );

        let mut container = v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(scroll_area);

        if total > shown {
            container = container.child(
                div()
                    .id("artifact-code-truncation-notice")
                    .test_support()
                    .flex_shrink_0()
                    .px(px(12.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child(format!(
                        "Showing first {} of {}. Use Copy or Save… for the full file.",
                        format_number(shown as u64),
                        count_label(total as u64, "line", "lines"),
                    )),
            );
        }

        container.into_any_element()
    }
}

/// Returns `true` when the Code view wraps the lines of `rev` instead of scrolling sideways:
/// for Markdown, plain text, and a block that names neither a language nor a file.
pub(super) fn wraps_long_lines(rev: &ArtifactRevision) -> bool {
    if rev.kind != ArtifactKind::Code {
        return false;
    }
    let Some(tag) = rev.language.as_deref().or(rev.filename.as_deref()) else {
        return true;
    };
    // The tag can be a language, a file name, or a language field that holds a file name.
    let extension = tag.rsplit('.').next().unwrap_or(tag);
    ["md", "markdown", "txt", "text", "plain", "plaintext"]
        .iter()
        .any(|text_tag| extension.eq_ignore_ascii_case(text_tag))
}

/// Returns the 1-based inclusive source lines `first..=last` of `content` without the final
/// line ending.
pub(super) fn source_lines_text(content: &str, first: usize, last: usize) -> String {
    let first = first.max(1);
    let lines: String = content
        .split_inclusive('\n')
        .skip(first - 1)
        .take((last + 1).saturating_sub(first))
        .collect();
    let text = lines.strip_suffix('\n').unwrap_or(&lines);
    text.strip_suffix('\r').unwrap_or(text).to_owned()
}

/// Gives the wrapped text list `line_count` rows and has their heights measured again, while
/// the first visible row stays where it is.
fn sync_text_list_state(list_state: &ListState, line_count: usize) {
    let old_count = list_state.item_count();
    let row_height = px(ARTIFACT_CODE_LINE_HEIGHT_PX);
    if old_count == 0 {
        list_state.reset_with_uniform_height(line_count, row_height);
        return;
    }
    if line_count > old_count {
        list_state.splice(old_count..old_count, line_count - old_count);
    } else {
        list_state.splice(line_count..old_count, 0);
    }
    // Marks every row as unmeasured. Known heights stay as estimates for the scrollbar.
    let _ = list_state.clone().with_uniform_item_height(row_height);
}

/// Appearance shared by all source rows of the Code view in one frame.
struct CodeRowStyle {
    pub(super) wrap: bool,
    gutter_width: Pixels,
    /// Number of rows that can be scrolled to.
    shown: usize,
    selected_range: Option<(usize, usize)>,
    selected_colors: Option<SelectedLineColors>,
    pub(super) palette: ShalePalette,
    mono: SharedString,
}

impl CodeRowStyle {
    /// Colors for the text of a line, if it is selected.
    fn line_colors(&self, line_no: usize) -> Option<SelectedLineColors> {
        let (first, last) = self.selected_range?;
        self.selected_colors
            .filter(|_| (first..=last).contains(&line_no))
    }

    fn render(
        &self,
        line_no: usize,
        text: &str,
        styled: StyledText,
        cx: &mut Context<ShaleRootView>,
    ) -> AnyElement {
        let p = self.palette;
        let line_colors = self.line_colors(line_no);
        let is_selected = line_colors.is_some();

        h_flex()
            .id(SharedString::from(format!("artifact-line-{line_no}")))
            .role(AccessRole::ListBoxOption)
            .aria_label(format!("Line {line_no}"))
            .aria_selected(is_selected)
            // Rows off screen do not exist, so assistive technology cannot count them itself.
            .aria_position_in_set(line_no)
            .aria_size_of_set(self.shown)
            .test_support()
            .map(|row| {
                if self.wrap {
                    row.w_full().min_w_0().pr(px(8.)).items_start()
                } else {
                    row.min_w_full()
                        .h(px(ARTIFACT_CODE_LINE_HEIGHT_PX))
                        .pr(px(ARTIFACT_CODE_SCROLLBAR_GUTTER_PX))
                        .items_center()
                }
            })
            .pl(px(8.))
            .py(px(1.))
            .gap(px(10.))
            .bg(if is_selected {
                p.selection
            } else {
                gpui_kit::transparent_black()
            })
            .hover(move |s| {
                s.bg(if is_selected {
                    p.selection
                } else {
                    p.sidebar_hover.opacity(0.6)
                })
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let extend = event.modifiers().shift;
                this.state.artifact_pane.select_line(line_no, extend);
                cx.notify();
            }))
            .child(
                div()
                    .w(self.gutter_width)
                    .flex_shrink_0()
                    .text_right()
                    .font_family(self.mono.clone())
                    .font_features(tabular_mono_features())
                    .text_size(px(11.5))
                    .line_height(px(18.))
                    .text_color(
                        line_colors.map_or(p.tertiary, |colors| colors.on_selection(p.primary)),
                    )
                    .cursor_pointer()
                    .child(format!("{line_no}")),
            )
            .child(
                div()
                    .id(SharedString::from(format!("artifact-line-code-{line_no}")))
                    .a11y_static_text(text.to_owned())
                    .test_support()
                    .map(|cell| {
                        if self.wrap {
                            cell.flex_1().min_w_0().whitespace_normal()
                        } else {
                            cell.flex_shrink_0().whitespace_nowrap()
                        }
                    })
                    .font_family(self.mono.clone())
                    .text_size(px(ARTIFACT_CODE_FONT_SIZE_PX))
                    .line_height(px(18.))
                    .text_color(p.foreground)
                    .child(styled),
            )
            .into_any_element()
    }
}
