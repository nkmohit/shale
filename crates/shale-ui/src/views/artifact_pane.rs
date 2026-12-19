//! Collapsible, resizable right-hand GPUI Artifact & Diff Side Pane.
//!
//! Renders extracted branch artifacts and ad-hoc code blocks 100% natively in
//! pure-Rust GPUI with zero WebView overhead:
//! - Syntax-highlighted code viewer with clickable 1-based line-number gutter
//! - Unified and side-by-side red/green diff renderer with hunk navigation
//! - Native Markdown, Mermaid vector diagram, and HTML/SVG structured preview
//! - Multi-turn revision switcher (`v1` ↔ `v2`), Copy, Save… (via `AppCommand`),
//!   and `Ask about selection` quoting directly into the composer input.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::{ScrollableElement as _, Scrollbar};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, FontWeight, HighlightStyle, Hsla, IntoElement,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, ParentElement as _, SharedString,
    Styled as _, StyledText, Window, div, point, prelude::*, px, uniform_list,
};
use shale_core::{
    AppCommand, ArtifactHistory, ArtifactKind, ArtifactRevision, DEFAULT_DIFF_CONTEXT_LINES,
    DiffLine, NotificationLevel, SideCell, SideCellKind, build_side_by_side_hunks,
    format_line_quote,
};

use crate::state::{ArtifactPaneState, ArtifactViewMode};
use crate::theme::{ShalePalette, tabular_mono_features};
use crate::views::rich_blocks::render_mermaid_diagram_card_with_id_suffix;
use crate::views::thread::{build_blockquote_style, build_markdown_style, code_block_copy_actions};
use crate::views::{ArtifactCodeScrollKey, ShaleRootView};

/// Maximum lines exposed in Code/Diff views to keep indexing and diff layout
/// bounded even for very large pasted files.
const MAX_VISIBLE_ARTIFACT_LINES: usize = 2_000;

/// Uniform row height (in pixels) for each monospace code line in the virtualized
/// Artifact Pane code viewer (`18px` line height + `2px` vertical padding).
const ARTIFACT_CODE_LINE_HEIGHT_PX: f32 = 20.0;

/// Computes the rendered width of the Artifact Pane while reserving at least
/// `360px` for the center Chat thread across all viewport sizes (including
/// `1280px` when both the Inspector and Artifact Pane are open).
#[must_use]
pub(crate) fn compute_artifact_pane_effective_width(
    viewport_w: f32,
    sidebar_collapsed: bool,
    inspector_visible: bool,
    desired_w: f32,
) -> f32 {
    let sidebar_w: f32 = if sidebar_collapsed { 0.0 } else { 248.0 };
    let inspector_w: f32 = if inspector_visible { 320.0 } else { 0.0 };
    let max_safe_w = (viewport_w - sidebar_w - inspector_w - 360.0).max(300.0);
    desired_w
        .min(max_safe_w)
        .clamp(300.0, crate::state::ARTIFACT_PANE_MAX_WIDTH)
}

impl ShaleRootView {
    /// Opens the right-hand Artifact Pane to a specific branch artifact revision,
    /// auto-collapsing the Inspector on viewports narrower than `1280px`.
    pub fn open_artifact_by_id(
        &mut self,
        artifact_id: String,
        version_idx: Option<usize>,
        preferred_mode: Option<ArtifactViewMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.auto_collapse_inspector_for_artifact_pane(window);
        let branch = self.state.branch_artifacts();
        let target = branch.iter().find(|h| h.id == artifact_id);
        let resolved_idx = version_idx.unwrap_or_else(|| {
            target
                .map(|h| h.revisions.len().saturating_sub(1))
                .unwrap_or(0)
        });
        let default_mode = preferred_mode.unwrap_or_else(|| {
            target
                .and_then(|h| h.revision(resolved_idx))
                .map(default_view_mode_for_revision)
                .unwrap_or(ArtifactViewMode::Code)
        });

        self.state.artifact_pane.open = true;
        self.state.artifact_pane.selected_artifact_id = Some(artifact_id);
        self.state.artifact_pane.ad_hoc_artifact = None;
        self.state.artifact_pane.selected_version_idx = resolved_idx;
        self.state.artifact_pane.view_mode = default_mode;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.active_hunk_idx = 0;
        self.state.artifact_pane.clear_selection();
        self.reset_artifact_code_scroll();
        cx.notify();
    }

    /// Opens the right-hand Artifact Pane directly from any fenced code/diff/HTML/SVG/Mermaid
    /// block inside a message (matching an extracted branch artifact when possible, or opening
    /// as an ad-hoc single-revision artifact for short snippets).
    pub fn open_artifact_from_code_block(
        &mut self,
        message_id: shale_core::MessageId,
        fence_info: Option<String>,
        code: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.auto_collapse_inspector_for_artifact_pane(window);
        let branch = self.state.branch_artifacts();

        // Try to match an existing revision in the branch history by message_id + content.
        for history in &branch {
            for (rev_idx, rev) in history.revisions.iter().enumerate() {
                if rev.message_id == message_id && rev.content.trim() == code.trim() {
                    let mode = default_view_mode_for_revision(rev);
                    self.state.artifact_pane.open = true;
                    self.state.artifact_pane.selected_artifact_id = Some(history.id.clone());
                    self.state.artifact_pane.ad_hoc_artifact = None;
                    self.state.artifact_pane.selected_version_idx = rev_idx;
                    self.state.artifact_pane.view_mode = mode;
                    self.state.artifact_pane.dropdown_open = false;
                    self.state.artifact_pane.active_hunk_idx = 0;
                    self.state.artifact_pane.clear_selection();
                    self.reset_artifact_code_scroll();
                    cx.notify();
                    return;
                }
            }
        }

        // Fall back to an ad-hoc single-revision artifact so even short snippets open cleanly.
        let ad_hoc =
            ArtifactHistory::from_ad_hoc(message_id, 0, fence_info.as_deref(), &code, true);
        let mode = ad_hoc
            .latest()
            .map(default_view_mode_for_revision)
            .unwrap_or(ArtifactViewMode::Code);
        self.state.artifact_pane.open = true;
        self.state.artifact_pane.selected_artifact_id = Some(ad_hoc.id.clone());
        self.state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
        self.state.artifact_pane.selected_version_idx = 0;
        self.state.artifact_pane.view_mode = mode;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.active_hunk_idx = 0;
        self.state.artifact_pane.clear_selection();
        self.reset_artifact_code_scroll();
        cx.notify();
    }

    /// Toggles the right-hand Artifact / Diff Side Pane open or closed.
    pub fn toggle_artifact_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.artifact_pane.open {
            self.close_artifact_pane(cx);
        } else {
            self.auto_collapse_inspector_for_artifact_pane(window);
            self.state.artifact_pane.open = true;
            self.state.artifact_pane.dropdown_open = false;
            if self.state.artifact_pane.selected_artifact_id.is_none()
                && let Some(latest) = self.state.branch_artifacts().into_iter().last()
            {
                let last_idx = latest.revisions.len().saturating_sub(1);
                let mode = latest
                    .revision(last_idx)
                    .map(default_view_mode_for_revision)
                    .unwrap_or(ArtifactViewMode::Code);
                self.state.artifact_pane.selected_artifact_id = Some(latest.id);
                self.state.artifact_pane.selected_version_idx = last_idx;
                self.state.artifact_pane.view_mode = mode;
            }
            cx.notify();
        }
    }

    /// Closes the Artifact Pane and restores the Inspector if it was auto-collapsed.
    pub fn close_artifact_pane(&mut self, cx: &mut Context<Self>) {
        self.state.artifact_pane.open = false;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.resizing_anchor = None;
        if self.state.artifact_pane.restore_inspector_on_close {
            self.state.artifact_pane.restore_inspector_on_close = false;
            self.state.inspector_collapsed = false;
        }
        cx.notify();
    }

    /// Copies the active artifact's full raw text to the clipboard.
    pub fn copy_active_artifact(&mut self, cx: &mut Context<Self>) {
        let Some((_, rev)) = self.state.active_artifact_revision() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(rev.content.clone()));
        self.state.push_notification(
            NotificationLevel::Success,
            "Copied artifact",
            format!(
                "Copied {} ({} lines) to clipboard.",
                rev.title, rev.line_count
            ),
        );
        cx.notify();
    }

    /// Emits [`AppCommand::ExportArtifact`] to save the active artifact off the UI thread.
    pub fn save_active_artifact(&mut self, cx: &mut Context<Self>) {
        let Some((_, rev)) = self.state.active_artifact_revision() else {
            return;
        };
        let filename = rev.suggested_filename();
        self.emit_command(AppCommand::ExportArtifact {
            filename: filename.clone(),
            content: rev.content,
        });
        self.state.push_notification(
            NotificationLevel::Info,
            "Saving artifact",
            format!("Exporting {filename}…"),
        );
        cx.notify();
    }

    /// Quotes the currently selected line range (or active artifact preview lines)
    /// into `composer_input` with filename & line numbers and focuses the composer.
    pub fn ask_about_artifact_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, rev)) = self.state.active_artifact_revision() else {
            return;
        };
        let total = rev.line_count.max(1);
        let (start_line, end_line) = self
            .state
            .artifact_pane
            .selected_line_range()
            .unwrap_or_else(|| (1, total.min(20)));
        let quote = format_line_quote(
            &rev.title,
            rev.language.as_deref(),
            &rev.content,
            start_line,
            end_line,
        );

        let existing = self.composer_input.read(cx).value().to_string();
        let combined = if existing.trim().is_empty() {
            quote
        } else {
            format!("{}\n\n{quote}", existing.trim_end())
        };
        self.composer_input.update(cx, |input, cx| {
            input.set_value(combined, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// Resets the virtualized Artifact Pane code viewer scroll offset back to line 1.
    pub(crate) fn reset_artifact_code_scroll(&self) {
        let mut scroll = self.artifact_code_scroll_handle.0.borrow_mut();
        scroll.deferred_scroll_to_item = None;
        scroll.base_handle.set_offset(point(px(0.), px(0.)));
    }

    /// Synchronizes `artifact_code_scroll_key` with the active revision and resets
    /// the scroll offset whenever the user switches to a different artifact or revision.
    fn sync_artifact_code_scroll_key(&mut self, next_key: ArtifactCodeScrollKey) {
        if self.artifact_code_scroll_key != next_key {
            self.artifact_code_scroll_key = next_key;
            self.reset_artifact_code_scroll();
        }
    }

    fn auto_collapse_inspector_for_artifact_pane(&mut self, window: &Window) {
        let viewport_w: f32 = window.viewport_size().width.into();
        if viewport_w < crate::state::ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH
            && !self.state.inspector_collapsed
        {
            self.state.inspector_collapsed = true;
            self.state.artifact_pane.restore_inspector_on_close = true;
        }
    }

    /// Renders the collapsible, resizable right-hand Artifact & Diff Side Pane.
    pub(crate) fn render_artifact_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let viewport_w: f32 = window.viewport_size().width.into();
        let inspector_visible = viewport_w >= crate::state::ARTIFACT_PANE_AUTO_COLLAPSE_WIDTH
            && !self.effective_inspector_collapsed(window);
        let effective_w = compute_artifact_pane_effective_width(
            viewport_w,
            self.state.sidebar_collapsed,
            inspector_visible,
            self.state.artifact_pane.width_px,
        );

        let branch_artifacts = self.state.branch_artifacts();
        let active_pair = self.state.active_artifact_revision_in(&branch_artifacts);
        let dropdown_open = self.state.artifact_pane.dropdown_open;
        let selected_range = self.state.artifact_pane.selected_line_range();
        let active_hunk_idx = self.state.artifact_pane.active_hunk_idx;

        let mut pane = h_flex()
            .id("shale-artifact-pane")
            .test_support()
            .w(px(effective_w))
            .min_w(px(300.))
            .max_w(px(effective_w))
            .h_full()
            .min_h_0()
            .flex_shrink_0()
            .bg(p.surface)
            .border_l_1()
            .border_color(p.border)
            .overflow_hidden();

        // Left-edge drag handle for resizing (360px–680px).
        let drag_handle = div()
            .id("artifact-pane-resize-handle")
            .w(px(5.))
            .h_full()
            .flex_shrink_0()
            .cursor_col_resize()
            .hover(|s| s.bg(p.primary.opacity(0.35)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let x: f32 = event.position.x.into();
                    this.state.artifact_pane.resizing_anchor =
                        Some((x, this.state.artifact_pane.width_px));
                    cx.notify();
                }),
            );

        let mut inner = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .overflow_hidden();

        // 1. Header bar
        inner = inner.child(self.render_artifact_header(
            active_pair.as_ref(),
            branch_artifacts.len(),
            p,
            mono.clone(),
            cx,
        ));

        // Optional Artifact selector dropdown list
        if dropdown_open {
            inner = inner.child(self.render_artifact_dropdown(
                &branch_artifacts,
                active_pair.as_ref().map(|(h, _)| h.id.as_str()),
                p,
                mono.clone(),
                cx,
            ));
        }

        // 2. Toolbar & Body
        if let Some((history, rev)) = active_pair {
            let scroll_key = ArtifactCodeScrollKey {
                artifact_id: Some(history.id.clone()),
                message_id: Some(rev.message_id),
                version: rev.version,
            };
            self.sync_artifact_code_scroll_key(scroll_key);

            let clamped_idx = self
                .state
                .artifact_pane
                .selected_version_idx
                .min(history.revisions.len().saturating_sub(1));
            let can_diff = history.can_diff(clamped_idx);
            let view_mode = ArtifactPaneState::effective_view_mode(
                self.state.artifact_pane.view_mode,
                can_diff,
                rev.supports_preview(),
            );
            let hunks = if can_diff
                && matches!(
                    view_mode,
                    ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff
                ) {
                history.hunks_for_revision(clamped_idx, DEFAULT_DIFF_CONTEXT_LINES)
            } else {
                Vec::new()
            };

            inner = inner.child(self.render_artifact_toolbar(
                &history,
                &rev,
                clamped_idx,
                view_mode,
                can_diff,
                hunks.len(),
                active_hunk_idx,
                selected_range,
                p,
                mono.clone(),
                cx,
            ));

            let (body_id, body) = match view_mode {
                ArtifactViewMode::Code => (
                    "artifact-code-view",
                    self.render_code_body(rev, selected_range, p, mono, cx),
                ),
                ArtifactViewMode::UnifiedDiff => (
                    "artifact-diff-unified",
                    self.render_unified_diff_body(&hunks, active_hunk_idx, p, mono),
                ),
                ArtifactViewMode::SplitDiff => {
                    let sbs_hunks = build_side_by_side_hunks(&hunks);
                    (
                        "artifact-diff-split",
                        self.render_split_diff_body(&sbs_hunks, active_hunk_idx, p, mono),
                    )
                }
                ArtifactViewMode::Preview => (
                    "artifact-preview-view",
                    self.render_preview_body(&rev, p, mono, cx),
                ),
            };

            inner = inner.child(
                v_flex()
                    .id(body_id)
                    .test_support()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .overflow_hidden()
                    .child(body),
            );
        } else {
            self.sync_artifact_code_scroll_key(ArtifactCodeScrollKey::default());
            inner = inner.child(
                v_flex()
                    .flex_1()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .p(px(24.))
                    .gap(px(8.))
                    .child(
                        Icon::new(IconName::FileText)
                            .small()
                            .text_color(p.muted_foreground),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child("No artifacts in this branch yet"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Click Open in Pane on any code, diff, HTML, SVG, or Mermaid block."),
                    ),
            );
        }

        pane = pane.child(drag_handle).child(inner);
        pane
    }

    fn render_artifact_header(
        &self,
        active: Option<&(ArtifactHistory, ArtifactRevision)>,
        branch_count: usize,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title, meta, version_count, current_version) = match active {
            Some((history, rev)) => {
                let bytes = format_byte_size(rev.byte_len);
                let live = if rev.closed { "" } else { " · streaming" };
                let meta = format!("{} lines · {}{}", rev.line_count, bytes, live);
                (
                    rev.title.clone(),
                    meta,
                    history.version_count(),
                    rev.version,
                )
            }
            None => ("Artifact Pane".to_owned(), "0 artifacts".to_owned(), 0, 0),
        };

        let mut header = h_flex()
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(8.))
            .gap(px(6.))
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border);

        // Left: dropdown selector + version switcher
        let mut left = h_flex().flex_1().min_w_0().gap(px(6.)).items_center();

        left = left.child(
            div()
                .id("artifact-pane-selector")
                .test_support()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(p.elevated)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .max_w(px(210.))
                .overflow_hidden()
                .hover(|s| s.border_color(p.primary.opacity(0.6)))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.dropdown_open =
                        !this.state.artifact_pane.dropdown_open;
                    cx.notify();
                }))
                .child(Icon::new(IconName::FileText).xsmall().text_color(p.primary))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .truncate()
                        .child(title),
                )
                .when(branch_count > 1, |el| {
                    el.child(
                        Icon::new(IconName::ChevronDown)
                            .xsmall()
                            .text_color(p.muted_foreground),
                    )
                }),
        );

        if version_count > 1 {
            left = left.child(
                h_flex()
                    .id("artifact-pane-version-pill")
                    .test_support()
                    .gap(px(2.))
                    .items_center()
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(p.muted)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        Button::new("artifact-version-prev")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronLeft)
                            .tooltip("Previous version")
                            .disabled(current_version <= 1)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_artifact_version(-1);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .px(px(4.))
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(format!("v{current_version} of {version_count}")),
                    )
                    .child(
                        Button::new("artifact-version-next")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronRight)
                            .tooltip("Next version")
                            .disabled(current_version >= version_count)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_artifact_version(1);
                                cx.notify();
                            })),
                    ),
            );
        }

        // Right: line/byte count + close button
        let right = h_flex()
            .gap(px(6.))
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_family(mono)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .child(meta),
            )
            .child(
                Button::new("artifact-pane-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close Artifact Pane (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_artifact_pane(cx);
                    })),
            );

        header = header.child(left).child(right);
        header
    }

    fn render_artifact_dropdown(
        &self,
        branch_artifacts: &[ArtifactHistory],
        active_id: Option<&str>,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut list = v_flex()
            .id("artifact-pane-dropdown")
            .test_support()
            .w_full()
            .max_h(px(200.))
            .overflow_y_scrollbar()
            .bg(p.popover)
            .border_b_1()
            .border_color(p.border)
            .p(px(6.))
            .gap(px(2.));

        if branch_artifacts.is_empty() {
            list = list.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child("No branch artifacts extracted"),
            );
        } else {
            for (idx, history) in branch_artifacts.iter().enumerate() {
                let is_selected = active_id == Some(history.id.as_str());
                let target_id = history.id.clone();
                let versions = history.version_count();
                let lang = history
                    .language
                    .as_deref()
                    .unwrap_or(kind_badge_label(history.kind))
                    .to_owned();

                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("artifact-dropdown-item-{idx}")))
                        .test_support()
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded(px(5.))
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .cursor_pointer()
                        .bg(if is_selected {
                            p.selection
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(p.sidebar_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_artifact_by_id(target_id.clone(), None, None, window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(if is_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(p.foreground)
                                .truncate()
                                .child(history.title.clone()),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(mono.clone())
                                        .text_color(p.muted_foreground)
                                        .child(lang),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(mono.clone())
                                        .text_color(p.primary)
                                        .child(format!("v{versions}")),
                                ),
                        ),
                );
            }
        }

        list
    }

    #[allow(clippy::too_many_arguments)]
    fn render_artifact_toolbar(
        &self,
        _history: &ArtifactHistory,
        rev: &ArtifactRevision,
        clamped_idx: usize,
        view_mode: ArtifactViewMode,
        can_diff: bool,
        hunk_count: usize,
        active_hunk_idx: usize,
        selected_range: Option<(usize, usize)>,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut bar = v_flex()
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .gap(px(6.))
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(p.background.opacity(0.4));

        // Row 1: Segmented view mode buttons + Hunk navigation
        let mut top_row = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(6.));

        let mut modes = h_flex()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(6.))
            .bg(p.muted)
            .border_1()
            .border_color(p.border);

        modes = modes.child(mode_segment_button(
            "artifact-mode-code",
            "Code",
            view_mode == ArtifactViewMode::Code,
            p,
            cx.listener(|this, _, _, cx| {
                this.state.artifact_pane.view_mode = ArtifactViewMode::Code;
                cx.notify();
            }),
        ));

        if can_diff {
            let diff_label = if rev.kind == ArtifactKind::Diff {
                "Diff".to_owned()
            } else {
                format!("Diff vs v{clamped_idx}")
            };
            modes = modes.child(mode_segment_button(
                "artifact-mode-unified-diff",
                diff_label,
                view_mode == ArtifactViewMode::UnifiedDiff,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::UnifiedDiff;
                    this.state.artifact_pane.active_hunk_idx = 0;
                    cx.notify();
                }),
            ));
            modes = modes.child(mode_segment_button(
                "artifact-mode-split-diff",
                "Split Diff",
                view_mode == ArtifactViewMode::SplitDiff,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::SplitDiff;
                    this.state.artifact_pane.active_hunk_idx = 0;
                    cx.notify();
                }),
            ));
        }

        if rev.supports_preview() {
            modes = modes.child(mode_segment_button(
                "artifact-mode-preview",
                "Preview",
                view_mode == ArtifactViewMode::Preview,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::Preview;
                    cx.notify();
                }),
            ));
        }

        top_row = top_row.child(modes);

        if matches!(
            view_mode,
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff
        ) && hunk_count > 0
        {
            let cur_display = active_hunk_idx.min(hunk_count.saturating_sub(1)) + 1;
            top_row = top_row.child(
                h_flex()
                    .gap(px(2.))
                    .items_center()
                    .child(
                        Button::new("artifact-hunk-prev")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronUp)
                            .tooltip("Previous diff hunk (Alt+Up)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_diff_hunk(-1);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_family(mono)
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format!("Hunk {cur_display}/{hunk_count}")),
                    )
                    .child(
                        Button::new("artifact-hunk-next")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ChevronDown)
                            .tooltip("Next diff hunk (Alt+Down)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_diff_hunk(1);
                                cx.notify();
                            })),
                    ),
            );
        }

        // Row 2: Action buttons (Copy, Save…, Ask about selection)
        let ask_label = match selected_range {
            Some((lo, hi)) if lo == hi => format!("Ask about L{lo}"),
            Some((lo, hi)) => format!("Ask about L{lo}-L{hi}"),
            None => "Ask about selection".to_owned(),
        };

        let actions_row = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(
                h_flex()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        Button::new("artifact-pane-copy")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .tooltip("Copy full artifact text")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_active_artifact(cx);
                            })),
                    )
                    .child(
                        Button::new("artifact-pane-save")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ExternalLink)
                            .label("Save…")
                            .tooltip("Save artifact to disk")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_active_artifact(cx);
                            })),
                    ),
            )
            .child(
                Button::new("artifact-pane-ask-selection")
                    .ghost()
                    .xsmall()
                    .label(ask_label)
                    .tooltip("Quote selected lines into composer")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ask_about_artifact_selection(window, cx);
                    })),
            );

        bar = bar.child(top_row).child(actions_row);
        bar
    }

    fn render_code_body(
        &self,
        rev: ArtifactRevision,
        selected_range: Option<(usize, usize)>,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let content = Arc::new(rev.content);
        let (line_ranges, total, widest_idx) =
            compute_code_line_ranges(content.as_str(), MAX_VISIBLE_ARTIFACT_LINES);
        let shown = line_ranges.len();
        let line_ranges = Arc::new(line_ranges);
        let lang: SharedString = rev.language.unwrap_or_default().into();
        let gutter_w = if total >= 1000 { 46.0 } else { 36.0 };

        let list_el = uniform_list(
            "artifact-code-scroll",
            shown,
            cx.processor(move |_this, range: Range<usize>, _window, cx| {
                let mut rows = Vec::with_capacity(range.len());
                for idx in range {
                    let Some(byte_range) = line_ranges.get(idx) else {
                        continue;
                    };
                    let text = content.get(byte_range.clone()).unwrap_or("");
                    let line_no = idx + 1;
                    let is_selected =
                        selected_range.is_some_and(|(lo, hi)| line_no >= lo && line_no <= hi);
                    let styled = highlight_code_line(text, lang.as_ref(), p);

                    rows.push(
                        h_flex()
                            .id(SharedString::from(format!("artifact-line-{line_no}")))
                            .test_support()
                            .min_w_full()
                            .h(px(ARTIFACT_CODE_LINE_HEIGHT_PX))
                            .px(px(8.))
                            .py(px(1.))
                            .gap(px(10.))
                            .items_center()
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
                            .on_click(cx.listener(
                                move |this, event: &gpui_kit::ClickEvent, _, cx| {
                                    let extend = event.modifiers().shift;
                                    this.state.artifact_pane.select_line(line_no, extend);
                                    cx.notify();
                                },
                            ))
                            .child(
                                div()
                                    .w(px(gutter_w))
                                    .flex_shrink_0()
                                    .text_right()
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_size(px(11.5))
                                    .line_height(px(18.))
                                    .text_color(if is_selected { p.primary } else { p.tertiary })
                                    .cursor_pointer()
                                    .child(format!("{line_no}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(mono.clone())
                                    .text_size(px(12.))
                                    .line_height(px(18.))
                                    .text_color(p.foreground)
                                    .whitespace_nowrap()
                                    .child(styled),
                            ),
                    );
                }
                rows
            }),
        )
        .size_full()
        .py(px(6.))
        .track_scroll(&self.artifact_code_scroll_handle)
        .with_width_from_item(Some(widest_idx))
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .test_support();

        let scroll_area = div()
            .relative()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(list_el)
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::vertical(&self.artifact_code_scroll_handle)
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
                        "Showing first {shown} of {total} lines. Use Copy or Save… for the full file."
                    )),
            );
        }

        container.into_any_element()
    }

    fn render_unified_diff_body(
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

        let mut rendered_lines = 0usize;
        for (hunk_idx, hunk) in hunks.iter().enumerate() {
            let is_active_hunk = hunk_idx == active_hunk_idx.min(hunks.len().saturating_sub(1));
            container = container.child(
                div()
                    .id(SharedString::from(format!(
                        "artifact-hunk-header-{hunk_idx}"
                    )))
                    .test_support()
                    .w_full()
                    .px(px(10.))
                    .py(px(4.))
                    .mt(if hunk_idx == 0 { px(0.) } else { px(6.) })
                    .bg(if is_active_hunk {
                        p.primary.opacity(0.16)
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
                        p.primary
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

                let (row_bg, marker_color, text_color) = match line {
                    DiffLine::Added { .. } => (p.success.opacity(0.14), p.success, p.foreground),
                    DiffLine::Removed { .. } => (p.danger.opacity(0.14), p.danger, p.foreground),
                    DiffLine::Equal { .. } => (
                        gpui_kit::transparent_black(),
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
                                .text_color(p.tertiary)
                                .child(old_str),
                        )
                        .child(
                            div()
                                .w(px(30.))
                                .flex_shrink_0()
                                .text_right()
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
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

    fn render_split_diff_body(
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
                        p.primary.opacity(0.16)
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
                        p.primary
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
                        .child(render_split_cell(row.left.as_ref(), true, p, mono.clone()))
                        .child(render_split_cell(
                            row.right.as_ref(),
                            false,
                            p,
                            mono.clone(),
                        )),
                );
            }
        }

        container.into_any_element()
    }

    fn render_preview_body(
        &self,
        rev: &ArtifactRevision,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut container = v_flex()
            .id("artifact-preview-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scrollbar()
            .p(px(14.))
            .gap(px(10.));

        if rev.is_markdown() {
            let md_style = build_markdown_style(p);
            let bq_style = build_blockquote_style(p);
            let id: SharedString = format!(
                "artifact-md-preview-{}-v{}",
                rev.message_id.as_uuid(),
                rev.version
            )
            .into();
            container = container.child(
                TextView::markdown(id, rev.content.clone())
                    .style(md_style)
                    .blockquote_style(bq_style)
                    .selectable(true)
                    .code_block_actions(code_block_copy_actions),
            );
            return container.into_any_element();
        }

        if rev.kind == ArtifactKind::Mermaid {
            let id_suffix = format!(
                "artifact-{}-v{}-b{}",
                rev.message_id.as_uuid(),
                rev.version,
                rev.block_index
            );
            container = container.child(render_mermaid_diagram_card_with_id_suffix(
                &id_suffix,
                &rev.content,
                rev.closed,
                p,
                cx,
            ));
            return container.into_any_element();
        }

        // Native pure-Rust HTML / SVG structured preview (zero WebView).
        let (badge, summary_title, details) = match rev.kind {
            ArtifactKind::Svg => summarize_svg_preview(&rev.content),
            ArtifactKind::Html => summarize_html_preview(&rev.content),
            _ => (
                "Preview".to_owned(),
                rev.title.clone(),
                vec![format!("{} lines", rev.line_count)],
            ),
        };

        container = container.child(
            v_flex()
                .w_full()
                .p(px(14.))
                .gap(px(8.))
                .rounded(px(8.))
                .bg(p.elevated)
                .border_1()
                .border_color(p.border)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .child(summary_title),
                        )
                        .child(
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(p.primary.opacity(0.16))
                                .text_size(px(10.5))
                                .font_family(mono.clone())
                                .text_color(p.primary)
                                .child(badge),
                        ),
                )
                .children(details.into_iter().map(|line| {
                    div()
                        .text_size(px(12.))
                        .text_color(p.muted_foreground)
                        .whitespace_normal()
                        .child(line)
                }))
                .child(
                    div()
                        .pt(px(4.))
                        .text_size(px(11.))
                        .font_family(mono)
                        .text_color(p.tertiary)
                        .child("Native GPUI preview (zero WebView). Switch to Code for full syntax-highlighted source."),
                ),
        );

        container.into_any_element()
    }
}

fn render_split_cell(
    cell: Option<&SideCell>,
    is_left: bool,
    p: ShalePalette,
    mono: SharedString,
) -> impl IntoElement {
    let (bg, marker, marker_color, line_no, text, text_color) = match cell {
        Some(c) => {
            let (bg, marker, marker_color, text_color) = match c.kind {
                SideCellKind::Added => (p.success.opacity(0.14), "+", p.success, p.foreground),
                SideCellKind::Removed => (p.danger.opacity(0.14), "-", p.danger, p.foreground),
                SideCellKind::Equal => (
                    gpui_kit::transparent_black(),
                    " ",
                    p.tertiary,
                    p.muted_foreground,
                ),
            };
            (
                bg,
                marker,
                marker_color,
                c.line_number.to_string(),
                c.content.clone(),
                text_color,
            )
        }
        None => (
            p.muted.opacity(0.45),
            " ",
            p.tertiary,
            String::new(),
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
            .text_color(p.tertiary)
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

fn mode_segment_button(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    p: ShalePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        .px(px(8.))
        .py(px(3.))
        .rounded(px(4.))
        .text_size(px(11.))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            p.foreground
        } else {
            p.muted_foreground
        })
        .bg(if active {
            p.elevated
        } else {
            gpui_kit::transparent_black()
        })
        .cursor_pointer()
        .whitespace_nowrap()
        .hover(|s| s.text_color(p.foreground))
        .on_click(on_click)
        .child(label.into())
}

fn default_view_mode_for_revision(rev: &ArtifactRevision) -> ArtifactViewMode {
    match rev.kind {
        ArtifactKind::Diff => ArtifactViewMode::UnifiedDiff,
        ArtifactKind::Mermaid => ArtifactViewMode::Preview,
        _ => ArtifactViewMode::Code,
    }
}

fn kind_badge_label(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Html => "html",
        ArtifactKind::Svg => "svg",
        ArtifactKind::Mermaid => "mermaid",
        ArtifactKind::Diff => "diff",
        ArtifactKind::Code => "code",
    }
}

fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Pure-Rust per-line syntax highlighter mapped to Shale's active theme palette.
///
/// Handles comments, quoted strings, numbers, keywords, types/macros, and diff
/// markers without panicking on arbitrary UTF-8 or streaming partial lines.
fn highlight_code_line(line: &str, lang: &str, p: ShalePalette) -> StyledText {
    if line.is_empty() {
        return StyledText::new(" ");
    }
    let highlights = compute_code_line_highlights(line, lang, p);
    StyledText::new(line.to_owned()).with_highlights(highlights)
}

fn compute_code_line_highlights(
    line: &str,
    lang: &str,
    p: ShalePalette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let style_color = |color: Hsla| HighlightStyle {
        color: Some(color),
        ..Default::default()
    };

    if matches!(lang, "diff" | "patch" | "udiff") {
        if line.starts_with('+') && !line.starts_with("+++") {
            highlights.push((0..line.len(), style_color(p.success)));
        } else if line.starts_with('-') && !line.starts_with("---") {
            highlights.push((0..line.len(), style_color(p.danger)));
        } else if line.starts_with("@@") {
            highlights.push((0..line.len(), style_color(p.primary)));
        }
        return highlights;
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Line comments (`//` or `#` for python/shell/yaml/toml)
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            highlights.push((i..len, style_color(p.tertiary)));
            break;
        }
        if bytes[i] == b'#'
            && matches!(
                lang,
                "py" | "python" | "sh" | "bash" | "zsh" | "yaml" | "yml" | "toml" | "rb" | "ruby"
            )
        {
            highlights.push((i..len, style_color(p.tertiary)));
            break;
        }

        // Rust lifetimes (`'a`, `'static`, `'_`) vs char literals (`'x'`, `'\n'`, `'\''`)
        if bytes[i] == b'\'' && matches!(lang, "rs" | "rust") {
            let start = i;
            if i + 2 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 3;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'\'' {
                        j += 1;
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if closed {
                    highlights.push((start..j, style_color(p.success)));
                    i = j;
                    continue;
                }
            } else if let Some(ch) = line.get(i + 1..).and_then(|s| s.chars().next()) {
                let after_ch = i + 1 + ch.len_utf8();
                if after_ch < len && bytes[after_ch] == b'\'' {
                    let end = after_ch + 1;
                    highlights.push((start..end, style_color(p.success)));
                    i = end;
                    continue;
                }
            }
            if i + 1 < len && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_') {
                let mut j = i + 2;
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                highlights.push((start..j, style_color(p.syntax_type_or_accent())));
                i = j;
                continue;
            }
            i += 1;
            continue;
        }

        // Quoted strings (`"..."` or `'...'`)
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            highlights.push((start..i, style_color(p.success)));
            continue;
        }

        // Numeric literals
        if bytes[i].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            highlights.push((start..i, style_color(p.warning)));
            continue;
        }

        // Identifiers / keywords / types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if let Some(word) = line.get(start..i) {
                if is_syntax_keyword(word) {
                    highlights.push((start..i, style_color(p.primary)));
                } else if word.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
                    highlights.push((start..i, style_color(p.syntax_type_or_accent())));
                }
            }
            continue;
        }

        // Advance cleanly by one UTF-8 character.
        let ch_len = line
            .get(i..)
            .and_then(|s| s.chars().next())
            .map_or(1, char::len_utf8);
        i = i.saturating_add(ch_len);
    }

    highlights
}

impl ShalePalette {
    /// Returns a distinct type/constant highlight color derived from the active palette.
    #[must_use]
    fn syntax_type_or_accent(self) -> Hsla {
        self.warning
    }
}

fn is_syntax_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "use"
            | "mod"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "where"
            | "type"
            | "const"
            | "static"
            | "true"
            | "false"
            | "self"
            | "Self"
            | "def"
            | "class"
            | "import"
            | "from"
            | "function"
            | "export"
            | "interface"
            | "var"
            | "package"
            | "func"
            | "SELECT"
            | "FROM"
            | "WHERE"
    )
}

fn summarize_html_preview(html: &str) -> (String, String, Vec<String>) {
    let title = extract_tag_inner(html, "title").unwrap_or_else(|| "HTML Document".to_owned());
    let mut details = Vec::new();
    if let Some(h1) = extract_tag_inner(html, "h1") {
        details.push(format!("Heading: {h1}"));
    }
    let tag_count = html.matches('<').count();
    details.push(format!(
        "{} lines · ~{} markup tags",
        html.lines().count(),
        tag_count / 2
    ));
    ("HTML".to_owned(), title, details)
}

fn summarize_svg_preview(svg: &str) -> (String, String, Vec<String>) {
    let mut details = Vec::new();
    if let Some(vb_start) = svg.find("viewBox=\"") {
        let rest = svg.get(vb_start + 9..).unwrap_or("");
        if let Some(vb_end) = rest.find('"')
            && let Some(vb) = rest.get(..vb_end)
        {
            details.push(format!("viewBox: {vb}"));
        }
    }
    let paths = svg.matches("<path").count();
    let rects = svg.matches("<rect").count();
    let circles = svg.matches("<circle").count();
    let texts = svg.matches("<text").count();
    details.push(format!(
        "Primitives: {paths} paths, {rects} rects, {circles} circles, {texts} text nodes"
    ));
    ("SVG".to_owned(), "SVG Vector Graphic".to_owned(), details)
}

fn extract_tag_inner(source: &str, tag: &str) -> Option<String> {
    let lower = source.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let open_idx = lower.find(&open)?;
    let after_open = source.get(open_idx + open.len()..)?;
    let gt = after_open.find('>')?;
    let body = after_open.get(gt + 1..)?;
    let lower_body = body.to_ascii_lowercase();
    let close_idx = lower_body.find(&close)?;
    let inner = body.get(..close_idx)?.trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

/// Scans `content` into byte ranges for at most `max_lines` lines (stripping
/// trailing `\r`), returning `(line_ranges, total_lines, widest_line_idx)`.
fn compute_code_line_ranges(content: &str, max_lines: usize) -> (Vec<Range<usize>>, usize, usize) {
    if content.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let bytes = content.as_bytes();
    let mut ranges = Vec::with_capacity(max_lines.min(256));
    let mut total = 0usize;
    let mut widest_idx = 0usize;
    let mut widest_len = 0usize;
    let mut start = 0usize;

    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if total < max_lines {
                let end = if idx > start && bytes[idx - 1] == b'\r' {
                    idx - 1
                } else {
                    idx
                };
                let len = end - start;
                if len > widest_len {
                    widest_len = len;
                    widest_idx = total;
                }
                ranges.push(start..end);
            }
            total += 1;
            start = idx + 1;
        }
    }

    if total < max_lines {
        let mut end = bytes.len();
        if end > start && bytes[end - 1] == b'\r' {
            end -= 1;
        }
        let len = end - start;
        if len > widest_len {
            widest_idx = total;
        }
        ranges.push(start..end);
    }
    total += 1;

    (ranges, total, widest_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_pane_width_reserves_chat_space_at_1280px_with_inspector() {
        // 1280 - 248 (sidebar) - 320 (inspector) - 360 (min chat) = 352px max safe width
        let w = compute_artifact_pane_effective_width(1280.0, false, true, 680.0);
        assert!(
            (w - 352.0).abs() < 0.01,
            "expected 352px at 1280px with inspector open, got {w}"
        );
        let remaining_chat = 1280.0 - 248.0 - 320.0 - w;
        assert!(
            remaining_chat >= 359.9,
            "chat column must retain at least 360px, got {remaining_chat}"
        );

        // With inspector collapsed at 1280px, up to 672px is available.
        let w_no_inspector = compute_artifact_pane_effective_width(1280.0, false, false, 680.0);
        assert!(
            (w_no_inspector - 672.0).abs() < 0.01,
            "expected 672px at 1280px with inspector collapsed, got {w_no_inspector}"
        );

        // At 1440px with inspector open: 1440 - 248 - 320 - 360 = 512px.
        let w_1440 = compute_artifact_pane_effective_width(1440.0, false, true, 680.0);
        assert!(
            (w_1440 - 512.0).abs() < 0.01,
            "expected 512px at 1440px with inspector open, got {w_1440}"
        );

        // At 1024px (inspector auto-hidden): 1024 - 248 - 360 = 416px.
        let w_1024 = compute_artifact_pane_effective_width(1024.0, false, false, 680.0);
        assert!(
            (w_1024 - 416.0).abs() < 0.01,
            "expected 416px at 1024px, got {w_1024}"
        );
    }

    fn test_palette() -> ShalePalette {
        let c = gpui_kit::hsla(0.0, 0.0, 0.5, 1.0);
        ShalePalette {
            is_dark: true,
            background: c,
            surface: c,
            sidebar_hover: c,
            elevated: c,
            popover: c,
            muted: c,
            border: c,
            border_subtle: c,
            input_border: c,
            foreground: c,
            muted_foreground: c,
            tertiary: gpui_kit::hsla(0.0, 0.0, 0.4, 1.0),
            primary: gpui_kit::hsla(0.6, 0.8, 0.6, 1.0),
            primary_hover: c,
            primary_foreground: c,
            ring: c,
            selection: c,
            success: gpui_kit::hsla(0.35, 0.7, 0.5, 1.0),
            warning: gpui_kit::hsla(0.12, 0.8, 0.55, 1.0),
            danger: gpui_kit::hsla(0.0, 0.8, 0.55, 1.0),
            info: c,
            syntax_key: c,
            syntax_string: c,
            syntax_number: c,
            syntax_punct: c,
            high_visibility_focus_ring: false,
            always_visible_focus_rings: false,
        }
    }

    #[test]
    fn highlight_code_line_handles_rust_lifetimes_and_char_literals() {
        let p = test_palette();
        let line = "fn parse<'a>(s: &'static str) -> char { 'x' }";
        let spans = compute_code_line_highlights(line, "rs", p);

        let lifetime_a_start = line.find("'a").unwrap();
        let lifetime_static_start = line.find("'static").unwrap();
        let char_lit_start = line.find("'x'").unwrap();

        // `'a` should NOT swallow the remainder of the line as a string literal.
        assert!(
            !spans
                .iter()
                .any(|(range, _)| range.start == lifetime_a_start
                    && range.end > lifetime_a_start + 2),
            "lifetime 'a must not consume the rest of the line: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|(range, _)| *range == (lifetime_a_start..lifetime_a_start + 2)),
            "lifetime 'a should be highlighted as its own token: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|(range, _)| *range == (lifetime_static_start..lifetime_static_start + 7)),
            "lifetime 'static should be highlighted as its own token: {spans:?}"
        );
        assert!(
            spans.iter().any(
                |(range, style)| *range == (char_lit_start..char_lit_start + 3)
                    && style.color == Some(p.success)
            ),
            "char literal 'x' should still highlight as a literal: {spans:?}"
        );

        // Escaped single-quote char literal `'\''` should also terminate cleanly.
        let esc_line = "let q = '\\''; let n = 42;";
        let esc_spans = compute_code_line_highlights(esc_line, "rust", p);
        let q_start = esc_line.find("'\\''").unwrap();
        assert!(
            esc_spans
                .iter()
                .any(|(range, style)| *range == (q_start..q_start + 4)
                    && style.color == Some(p.success)),
            "escaped char literal should terminate at closing quote: {esc_spans:?}"
        );
        let num_start = esc_line.find("42").unwrap();
        assert!(
            esc_spans
                .iter()
                .any(|(range, style)| *range == (num_start..num_start + 2)
                    && style.color == Some(p.warning)),
            "tokens after escaped char literal should still highlight: {esc_spans:?}"
        );
    }

    #[test]
    fn compute_code_line_ranges_handles_crlf_empty_and_large_cap() {
        let (empty_ranges, empty_total, empty_widest) = compute_code_line_ranges("", 100);
        assert!(empty_ranges.is_empty());
        assert_eq!(empty_total, 0);
        assert_eq!(empty_widest, 0);

        let sample = "first\r\nsecond longest line here\r\nthird\n";
        let (ranges, total, widest) = compute_code_line_ranges(sample, 100);
        assert_eq!(total, 4);
        assert_eq!(widest, 1);
        let slices: Vec<&str> = ranges.iter().map(|r| &sample[r.clone()]).collect();
        assert_eq!(
            slices,
            vec!["first", "second longest line here", "third", ""]
        );

        // 2,500 lines capped at MAX_VISIBLE_ARTIFACT_LINES (2,000).
        let big: String = (1..=2_500)
            .map(|n| format!("let line_{n} = {n};"))
            .collect::<Vec<_>>()
            .join("\n");
        let (big_ranges, big_total, big_widest) =
            compute_code_line_ranges(&big, MAX_VISIBLE_ARTIFACT_LINES);
        assert_eq!(big_total, 2_500);
        assert_eq!(big_ranges.len(), MAX_VISIBLE_ARTIFACT_LINES);
        assert_eq!(&big[big_ranges[0].clone()], "let line_1 = 1;");
        assert_eq!(
            &big[big_ranges[MAX_VISIBLE_ARTIFACT_LINES - 1].clone()],
            "let line_2000 = 2000;"
        );
        assert!(big_widest < MAX_VISIBLE_ARTIFACT_LINES);
    }
}
