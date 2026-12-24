//! Collapsible, resizable right-hand GPUI Artifact & Diff Side Pane.
//!
//! Renders extracted branch artifacts and ad-hoc code blocks 100% natively in
//! pure-Rust GPUI with zero WebView overhead:
//! - Syntax-highlighted code viewer with clickable 1-based line-number gutter
//! - Unified and side-by-side red/green diff renderer with hunk navigation
//! - Native Markdown, Mermaid vector diagram, and HTML/SVG structured preview
//! - Multi-turn revision switcher (`v1` ↔ `v2`), Copy, Save… (via `AppCommand`),
//!   and `Ask about selection` quoting directly into the composer input.

use std::borrow::Borrow;
use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, FocusHandle, FontWeight, HighlightStyle,
    Hsla, IntoElement, MouseButton, MouseDownEvent, ParentElement as _, SharedString, Styled as _,
    StyledText, Window, div, prelude::*, px,
};
use shale_core::{
    AppCommand, ArtifactHistory, ArtifactKind, ArtifactRevision, DEFAULT_DIFF_CONTEXT_LINES,
    DiffLine, NotificationLevel, SideCell, SideCellKind, build_side_by_side_hunks,
    format_line_quote,
};

use crate::state::{ArtifactPaneState, ArtifactViewMode};
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, TintedRowColors, tabular_mono_features};
use crate::views::rich_blocks::{BoundedGenCache, render_mermaid_diagram_card_with_id_suffix};
use crate::views::thread::{build_blockquote_style, build_markdown_style, code_block_copy_actions};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

/// Maximum lines rendered eagerly in a single frame in Code/Diff views to keep
/// frame pacing well under 8.3 ms even for very large pasted files.
const MAX_VISIBLE_ARTIFACT_LINES: usize = 2_000;

/// Entries per generation in the syntax-highlight cache (total max entries = `2 * 2,048 = 4,096`,
/// large enough to keep a full `MAX_VISIBLE_ARTIFACT_LINES` view hot in the active generation).
const HIGHLIGHT_CACHE_GEN_CAP: usize = 2_048;

/// Maximum retained byte weight per generation in the syntax-highlight cache
/// (total max retained weight across both generations = `2 * 2 MiB = 4 MiB`),
/// accounting for cached line text, language tag, and computed
/// `(Range<usize>, HighlightStyle)` span buffers.
const HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES: usize = 2 * 1024 * 1024;

/// Maximum single-line byte length eligible for syntax-highlight memoization.
const MAX_CACHED_CODE_LINE_BYTES: usize = 4 * 1024;

/// Maximum computed highlight spans per line eligible for memoization.
/// Especially dense lines (e.g. thousands of single-token numbers within 4 KiB) are
/// rendered directly so they cannot bloat resident memory or thrash normal cached lines.
const MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE: usize = 256;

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
        self.show_artifact_pane(window);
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

        self.state.artifact_pane.selected_artifact_id = Some(artifact_id);
        self.state.artifact_pane.ad_hoc_artifact = None;
        self.state.artifact_pane.selected_version_idx = resolved_idx;
        self.state.artifact_pane.view_mode = default_mode;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.active_hunk_idx = 0;
        self.state.artifact_pane.clear_selection();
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
        self.show_artifact_pane(window);
        let branch = self.state.branch_artifacts();

        // Try to match an existing revision in the branch history by message_id + content.
        for history in &branch {
            for (rev_idx, rev) in history.revisions.iter().enumerate() {
                if rev.message_id == message_id && rev.content.trim() == code.trim() {
                    let mode = default_view_mode_for_revision(rev);
                    self.state.artifact_pane.selected_artifact_id = Some(history.id.clone());
                    self.state.artifact_pane.ad_hoc_artifact = None;
                    self.state.artifact_pane.selected_version_idx = rev_idx;
                    self.state.artifact_pane.view_mode = mode;
                    self.state.artifact_pane.dropdown_open = false;
                    self.state.artifact_pane.active_hunk_idx = 0;
                    self.state.artifact_pane.clear_selection();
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
        self.state.artifact_pane.selected_artifact_id = Some(ad_hoc.id.clone());
        self.state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
        self.state.artifact_pane.selected_version_idx = 0;
        self.state.artifact_pane.view_mode = mode;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.active_hunk_idx = 0;
        self.state.artifact_pane.clear_selection();
        cx.notify();
    }

    /// Toggles the right-hand Artifact / Diff Side Pane open or closed.
    pub fn toggle_artifact_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.artifact_pane.open {
            self.close_artifact_pane(cx);
        } else {
            self.show_artifact_pane(window);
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
        let was_open = std::mem::replace(&mut self.state.artifact_pane.open, false);
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.resizing_anchor = None;
        if self.state.artifact_pane.restore_inspector_on_close {
            self.state.artifact_pane.restore_inspector_on_close = false;
            self.state.inspector_collapsed = false;
        }
        if was_open {
            self.persist_preferences();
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
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    fn show_artifact_pane(&mut self, window: &Window) {
        self.auto_collapse_inspector_for_artifact_pane(window);
        if !self.state.artifact_pane.open {
            self.state.artifact_pane.open = true;
            self.persist_preferences();
        }
    }

    /// Ends a drag of the pane's left edge and saves the width, once per drag.
    pub(crate) fn finish_artifact_pane_resize(&mut self, cx: &mut Context<Self>) {
        if self.state.artifact_pane.resizing_anchor.take().is_some() {
            self.persist_preferences();
            cx.notify();
        }
    }

    pub(crate) fn auto_collapse_inspector_for_artifact_pane(&mut self, window: &Window) {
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

        let selector_focus = self.artifact_selector_focus.clone();

        // 1. Header bar
        inner = inner.child(self.render_artifact_header(
            active_pair.as_ref(),
            branch_artifacts.len(),
            &selector_focus,
            p,
            mono.clone(),
            cx,
        ));

        // Optional Artifact selector dropdown list
        if dropdown_open {
            inner = inner.child(self.render_artifact_dropdown(
                &branch_artifacts,
                active_pair.as_ref().map(|(h, _)| h.id.as_str()),
                &selector_focus,
                p,
                mono.clone(),
                window,
                cx,
            ));
        }

        // 2. Toolbar & Body
        if let Some((history, rev)) = active_pair {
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
                    self.render_code_body(&rev, selected_range, p, mono, cx),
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
                    self.render_preview_body(&rev, effective_w, p, mono, cx),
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
        selector_focus: &FocusHandle,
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
                .aria_label(format!("Choose artifact, current: {title}"))
                .track_focus(selector_focus)
                .tab_index(0)
                .tab_stop(true)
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
                .shale_focus_ring(p)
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
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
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
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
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

    #[allow(clippy::too_many_arguments)]
    fn render_artifact_dropdown(
        &self,
        branch_artifacts: &[ArtifactHistory],
        active_id: Option<&str>,
        selector_focus: &FocusHandle,
        p: ShalePalette,
        mono: SharedString,
        window: &mut Window,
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
                let row_focus = keyed_focus_handle(("focus-artifact-dropdown", idx), window, cx);
                let selector_focus = selector_focus.clone();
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
                        .aria_label(history.title.clone())
                        .track_focus(&row_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .w_full()
                        .px(px(7.))
                        .py(px(4.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(gpui_kit::transparent_black())
                        .shale_focus_ring(p)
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
                            // Choosing a row closes the dropdown, so return to its selector.
                            selector_focus.focus(window, cx);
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
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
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
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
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
                            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                // The second click of a double click would save a second,
                                // numbered copy.
                                if event.click_count() > 1 {
                                    return;
                                }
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
        rev: &ArtifactRevision,
        selected_range: Option<(usize, usize)>,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lines: Vec<&str> = if rev.content.is_empty() {
            Vec::new()
        } else {
            rev.content.split('\n').collect()
        };
        let total = lines.len();
        let shown = total.min(MAX_VISIBLE_ARTIFACT_LINES);
        let lang = rev.language.as_deref().unwrap_or("");
        let gutter_w = if total >= 1000 { 46.0 } else { 36.0 };

        let mut container = v_flex()
            .id("artifact-code-scroll")
            .size_full()
            .min_w_0()
            .overflow_y_scrollbar()
            .py(px(6.));

        let selected_line_colors = selected_range.map(|_| SelectedLineColors::derive(p));

        for (idx, raw_line) in lines.iter().take(shown).enumerate() {
            let line_no = idx + 1;
            let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let is_selected = selected_range.is_some_and(|(lo, hi)| line_no >= lo && line_no <= hi);

            let line_colors = selected_line_colors.filter(|_| is_selected);

            let styled = highlight_code_line(text, lang, p, line_colors);

            container = container.child(
                h_flex()
                    .id(SharedString::from(format!("artifact-line-{line_no}")))
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .px(px(8.))
                    .py(px(1.))
                    .gap(px(10.))
                    .items_start()
                    .bg(if is_selected {
                        p.selection
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| {
                        s.bg(if is_selected {
                            p.selection
                        } else {
                            p.sidebar_hover.opacity(0.6)
                        })
                    })
                    .on_click(
                        cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                            let extend = event.modifiers().shift;
                            this.state.artifact_pane.select_line(line_no, extend);
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(gutter_w))
                            .flex_shrink_0()
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_size(px(11.5))
                            .line_height(px(18.))
                            .text_color(
                                line_colors
                                    .map_or(p.tertiary, |colors| colors.on_selection(p.primary)),
                            )
                            .cursor_pointer()
                            .child(format!("{line_no}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(mono.clone())
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(p.foreground)
                            .whitespace_normal()
                            .child(styled),
                    ),
            );
        }

        if total > shown {
            container = container.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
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

    fn render_preview_body(
        &self,
        rev: &ArtifactRevision,
        pane_width: f32,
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
            // Account for container padding (`p(14)` -> 28px) and card border (2px).
            let available_card_width = (pane_width - 30.0).max(180.0);
            container = container.child(render_mermaid_diagram_card_with_id_suffix(
                &id_suffix,
                &rev.content,
                rev.closed,
                Some(available_card_width),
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
                                .text_color(p.text_on_tint(p.primary, 0.16, p.elevated))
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
        .tab_index(0)
        .shale_focus_ring(p)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct HslaBits([u32; 4]);

impl HslaBits {
    fn from_hsla(c: Hsla) -> Self {
        let norm = |v: f32| {
            if v == 0.0 {
                0.0_f32.to_bits()
            } else {
                v.to_bits()
            }
        };
        Self([norm(c.h), norm(c.s), norm(c.l), norm(c.a)])
    }
}

/// Palette key capturing every color and theme mode that affects syntax highlighting.
/// Changing any of these colors (e.g. light/dark or community theme switch) invalidates
/// cached highlight spans cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct HighlightPaletteKey {
    is_dark: bool,
    primary: HslaBits,
    tertiary: HslaBits,
    success: HslaBits,
    warning: HslaBits,
    danger: HslaBits,
    syntax_type: HslaBits,
}

impl HighlightPaletteKey {
    fn from_palette(p: ShalePalette) -> Self {
        Self {
            is_dark: p.is_dark,
            primary: HslaBits::from_hsla(p.primary),
            tertiary: HslaBits::from_hsla(p.tertiary),
            success: HslaBits::from_hsla(p.success),
            warning: HslaBits::from_hsla(p.warning),
            danger: HslaBits::from_hsla(p.danger),
            syntax_type: HslaBits::from_hsla(p.syntax_type_or_accent()),
        }
    }
}

trait HighlightKey {
    fn as_pair(&self) -> (&str, &str);
}

#[derive(Debug, Clone)]
struct OwnedHighlightKey {
    lang: Box<str>,
    line: SharedString,
}

struct BorrowedHighlightKey<'a> {
    lang: &'a str,
    line: &'a str,
}

impl HighlightKey for OwnedHighlightKey {
    fn as_pair(&self) -> (&str, &str) {
        (&self.lang, self.line.as_ref())
    }
}

impl HighlightKey for BorrowedHighlightKey<'_> {
    fn as_pair(&self) -> (&str, &str) {
        (self.lang, self.line)
    }
}

impl<'a> Borrow<dyn HighlightKey + 'a> for OwnedHighlightKey {
    fn borrow(&self) -> &(dyn HighlightKey + 'a) {
        self
    }
}

impl PartialEq for dyn HighlightKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for dyn HighlightKey + '_ {}

impl Hash for dyn HighlightKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (lang, line) = self.as_pair();
        lang.hash(state);
        line.hash(state);
    }
}

impl PartialEq for OwnedHighlightKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_pair() == other.as_pair()
    }
}

impl Eq for OwnedHighlightKey {}

impl Hash for OwnedHighlightKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (lang, line) = self.as_pair();
        lang.hash(state);
        line.hash(state);
    }
}

#[derive(Debug, Clone)]
struct CachedHighlightedLine {
    text: SharedString,
    highlights: Arc<[(Range<usize>, HighlightStyle)]>,
}

/// Estimated retained byte weight of a single cached highlight entry, accounting for
/// key/value metadata, source line and language bytes, and the computed
/// `(Range<usize>, HighlightStyle)` span slice.
fn highlight_entry_weight_bytes(line_len: usize, lang_len: usize, span_count: usize) -> usize {
    std::mem::size_of::<OwnedHighlightKey>()
        .saturating_add(std::mem::size_of::<CachedHighlightedLine>())
        .saturating_add(line_len)
        .saturating_add(lang_len)
        .saturating_add(
            span_count.saturating_mul(std::mem::size_of::<(Range<usize>, HighlightStyle)>()),
        )
}

/// Strictly bounded syntax-highlight cache invalidated automatically on palette changes.
///
/// Bounded by both entry count (`<= 2 * HIGHLIGHT_CACHE_GEN_CAP`) and retained byte
/// weight (`<= 2 * HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES`) across both generations, while
/// skipping especially dense span results (`> MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE`).
#[derive(Debug)]
struct HighlightLineCache {
    active_palette: Option<HighlightPaletteKey>,
    inner: BoundedGenCache<OwnedHighlightKey, CachedHighlightedLine>,
}

impl Default for HighlightLineCache {
    fn default() -> Self {
        Self {
            active_palette: None,
            inner: BoundedGenCache::with_weight_cap(
                HIGHLIGHT_CACHE_GEN_CAP,
                HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES,
            ),
        }
    }
}

impl HighlightLineCache {
    #[cfg(test)]
    fn with_gen_cap(gen_cap: usize) -> Self {
        Self::with_limits(gen_cap, HIGHLIGHT_CACHE_GEN_WEIGHT_BYTES)
    }

    #[cfg(test)]
    fn with_limits(gen_cap: usize, gen_weight_cap: usize) -> Self {
        Self {
            active_palette: None,
            inner: BoundedGenCache::with_weight_cap(gen_cap, gen_weight_cap),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.len()
    }

    #[cfg(test)]
    const fn max_entries(&self) -> usize {
        self.inner.max_entries()
    }

    #[cfg(test)]
    const fn retained_weight_bytes(&self) -> usize {
        self.inner.retained_weight()
    }

    #[cfg(test)]
    const fn max_weight_bytes(&self) -> usize {
        self.inner.max_weight()
    }

    fn get_or_highlight_with(
        &mut self,
        line: &str,
        lang: &str,
        p: ShalePalette,
        compute: impl FnOnce(&str, &str, ShalePalette) -> Vec<(Range<usize>, HighlightStyle)>,
    ) -> CachedHighlightedLine {
        let palette_key = HighlightPaletteKey::from_palette(p);
        if self.active_palette != Some(palette_key) {
            self.inner.clear();
            self.active_palette = Some(palette_key);
        }

        if line.len() > MAX_CACHED_CODE_LINE_BYTES {
            return CachedHighlightedLine {
                text: SharedString::from(line.to_owned()),
                highlights: Arc::from(compute(line, lang, p)),
            };
        }

        let lookup = BorrowedHighlightKey { lang, line };
        if let Some(hit) = self.inner.get_cloned(&lookup as &dyn HighlightKey) {
            return hit;
        }

        let computed = compute(line, lang, p);
        let span_count = computed.len();
        let entry = CachedHighlightedLine {
            text: SharedString::from(line.to_owned()),
            highlights: Arc::from(computed),
        };
        if span_count > MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE {
            return entry;
        }
        let weight = highlight_entry_weight_bytes(line.len(), lang.len(), span_count);
        if weight > self.inner.gen_weight_cap() {
            return entry;
        }
        let key = OwnedHighlightKey {
            lang: lang.into(),
            line: entry.text.clone(),
        };
        self.inner.insert_weighted(key, entry.clone(), weight);
        entry
    }
}

thread_local! {
    static HIGHLIGHT_LINE_CACHE: RefCell<HighlightLineCache> =
        RefCell::new(HighlightLineCache::default());
}

/// Drops all memoized artifact syntax-highlight lines (called on conversation switch).
pub(crate) fn clear_highlight_cache() {
    HIGHLIGHT_LINE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.inner.clear();
        }
    });
}

fn cached_highlight_code_line(line: &str, lang: &str, p: ShalePalette) -> CachedHighlightedLine {
    HIGHLIGHT_LINE_CACHE.with(|cache| {
        if let Ok(mut cache) = cache.try_borrow_mut() {
            cache.get_or_highlight_with(line, lang, p, compute_code_line_highlights)
        } else {
            CachedHighlightedLine {
                text: SharedString::from(line.to_owned()),
                highlights: Arc::from(compute_code_line_highlights(line, lang, p)),
            }
        }
    })
}

/// Highlight colors for selected code lines, readable on the selection over the pane's surface.
#[derive(Debug, Clone, Copy)]
struct SelectedLineColors {
    /// Every color [`compute_code_line_highlights`] uses, with its replacement.
    replacements: [(Hsla, Hsla); 5],
}

impl SelectedLineColors {
    fn derive(p: ShalePalette) -> Self {
        let painted = p.surface.blend(p.selection);
        Self {
            replacements: [p.tertiary, p.primary, p.success, p.warning, p.danger]
                .map(|color| (color, p.text_on(color, painted))),
        }
    }

    fn on_selection(self, color: Hsla) -> Hsla {
        self.replacements
            .iter()
            .find(|(original, _)| *original == color)
            .map_or(color, |(_, replacement)| *replacement)
    }
}

/// Pure-Rust per-line syntax highlighter mapped to Shale's active theme palette.
///
/// Handles comments, quoted strings, numbers, keywords, types/macros, and diff
/// markers without panicking on arbitrary UTF-8 or streaming partial lines.
///
/// `selected` recolors the cached result instead of highlighting with a second palette, because
/// the cache is cleared whenever the palette changes.
fn highlight_code_line(
    line: &str,
    lang: &str,
    p: ShalePalette,
    selected: Option<SelectedLineColors>,
) -> StyledText {
    if line.is_empty() {
        return StyledText::new(" ");
    }
    let cached = cached_highlight_code_line(line, lang, p);
    let highlights = cached.highlights.iter().cloned().map(|(range, mut style)| {
        if let Some(selected) = selected {
            style.color = style.color.map(|color| selected.on_selection(color));
        }
        (range, style)
    });
    StyledText::new(cached.text).with_highlights(highlights)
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
            warning_on_tint: c,
            primary_on_tint: c,
            success_on_tint: c,
            danger_on_tint: c,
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
    fn selected_code_lines_stay_readable_in_every_theme() {
        // Same inputs as the palette: the selection is painted over the pane's surface.
        for theme in crate::theme::builtin_all_themes() {
            let mut p = test_palette();
            p.is_dark = theme.appearance == shale_core::ThemeAppearance::Dark;
            p.surface = crate::theme::core_rgba_to_hsla(theme.surface);
            p.selection = crate::theme::core_rgba_to_hsla(theme.selection);
            p.foreground = crate::theme::core_rgba_to_hsla(theme.text);
            p.tertiary = crate::theme::core_rgba_to_hsla(theme.syntax.comment);
            p.primary = crate::theme::core_rgba_to_hsla(theme.accent);
            p.success = crate::theme::core_rgba_to_hsla(theme.success);
            p.warning = crate::theme::core_rgba_to_hsla(theme.warning);
            p.danger = crate::theme::core_rgba_to_hsla(theme.error);

            let painted = p.surface.blend(p.selection);
            let colors = SelectedLineColors::derive(p);
            let code = "let n = \"text\" + 42 + 'x' + Type; // note";
            let mut spans = compute_code_line_highlights(code, "rs", p);
            for diff_line in ["+added", "-removed", "@@ -1 +1 @@"] {
                spans.extend(compute_code_line_highlights(diff_line, "diff", p));
            }
            assert!(spans.len() >= 9, "{}: {spans:?}", theme.name);
            for (range, style) in spans {
                let color = colors.on_selection(style.color.expect("span color"));
                let ratio = crate::theme::hsla_contrast_ratio_over(color, painted);
                assert!(ratio >= 4.5, "{}: {range:?} is {ratio:.2}:1", theme.name);
            }
        }
    }

    fn test_light_palette() -> ShalePalette {
        let mut p = test_palette();
        p.is_dark = false;
        p.primary = gpui_kit::hsla(0.65, 0.75, 0.42, 1.0);
        p.tertiary = gpui_kit::hsla(0.0, 0.0, 0.35, 1.0);
        p.success = gpui_kit::hsla(0.38, 0.65, 0.32, 1.0);
        p.warning = gpui_kit::hsla(0.09, 0.78, 0.38, 1.0);
        p.danger = gpui_kit::hsla(0.0, 0.72, 0.42, 1.0);
        p
    }

    #[test]
    fn highlight_line_cache_hits_and_distinguishes_languages() {
        let mut cache = HighlightLineCache::with_gen_cap(8);
        let p = test_palette();
        let line = "# comment or rust attr: fn main() {}";
        let mut calls = 0usize;

        let py_first = cache.get_or_highlight_with(line, "py", p, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        let py_second = cache.get_or_highlight_with(line, "py", p, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(
            calls, 1,
            "repeated call with same line/lang/palette must hit"
        );
        assert!(Arc::ptr_eq(&py_first.highlights, &py_second.highlights));
        assert_eq!(py_first.text.as_ptr(), py_second.text.as_ptr());

        // Same line under `"rs"` must NOT collide with `"py"` (where `#` comments out the line).
        let rs_entry = cache.get_or_highlight_with(line, "rs", p, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 2);
        assert_ne!(py_first.highlights.as_ref(), rs_entry.highlights.as_ref());
        assert_eq!(cache.len(), 2);

        // Thread-local helper also returns identical Arc allocations on repeated calls.
        let sample = "let total_count_across_frames: usize = 42;";
        let tl1 = cached_highlight_code_line(sample, "rs", p);
        let tl2 = cached_highlight_code_line(sample, "rs", p);
        assert!(Arc::ptr_eq(&tl1.highlights, &tl2.highlights));
        assert_eq!(tl1.text, tl2.text);
        assert_eq!(tl1.text.as_ptr(), tl2.text.as_ptr());
    }

    #[test]
    fn highlight_line_cache_invalidates_on_theme_and_palette_changes() {
        let mut cache = HighlightLineCache::with_gen_cap(8);
        let dark = test_palette();
        let light = test_light_palette();
        let line = "pub fn answer() -> usize { 42 }";
        let mut calls = 0usize;

        let dark_res = cache.get_or_highlight_with(line, "rs", dark, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 1);
        assert_eq!(dark_res.highlights[0].1.color, Some(dark.primary));

        // Switching from dark to light invalidates the cache and produces light colors.
        let light_res = cache.get_or_highlight_with(line, "rs", light, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 2, "theme switch must invalidate cached highlights");
        assert_eq!(light_res.highlights[0].1.color, Some(light.primary));
        assert_ne!(
            dark_res.highlights[0].1.color,
            light_res.highlights[0].1.color
        );
        assert_eq!(
            cache.len(),
            1,
            "old theme entries should be cleared on switch"
        );

        // Repeated call under light hits the cache.
        let light_hit = cache.get_or_highlight_with(line, "rs", light, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 2);
        assert!(Arc::ptr_eq(&light_res.highlights, &light_hit.highlights));

        // Mutating a single syntax color within the same dark/light mode also invalidates.
        let mut custom_light = light;
        custom_light.primary = gpui_kit::hsla(0.82, 0.70, 0.48, 1.0);
        let custom_res = cache.get_or_highlight_with(line, "rs", custom_light, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 3, "palette color change must invalidate cache");
        assert_eq!(custom_res.highlights[0].1.color, Some(custom_light.primary));
    }

    #[test]
    fn highlight_line_cache_enforces_eviction_bound_and_skips_oversized_lines() {
        let mut cache = HighlightLineCache::with_gen_cap(8);
        let p = test_palette();

        for i in 0..100 {
            let line = format!("let value_{i} = {i};");
            let _ = cache.get_or_highlight_with(&line, "rs", p, compute_code_line_highlights);
            assert!(
                cache.len() <= cache.max_entries(),
                "highlight cache len {} exceeded bound {}",
                cache.len(),
                cache.max_entries()
            );
        }
        assert!(cache.len() <= cache.max_entries());

        // Oversized line bypasses the cache without panicking or growing it.
        let before = cache.len();
        let huge = format!(
            "let x = \"{}\";",
            "a".repeat(MAX_CACHED_CODE_LINE_BYTES + 64)
        );
        let res = cache.get_or_highlight_with(&huge, "rs", p, compute_code_line_highlights);
        assert_eq!(res.text.as_ref(), huge.as_str());
        assert_eq!(cache.len(), before);
    }

    #[test]
    fn highlight_line_cache_bounds_retained_weight_for_dense_inputs() {
        let p = test_palette();

        // 1. Pathological dense lines that fit within the 4 KiB source guard yet produce
        //    >2,000 separate numeric spans (e.g. unique prefix + `"1 ".repeat(2040)`).
        let mut ultra_dense_cache = HighlightLineCache::default();
        let normal_line = "pub fn keep_me_hot() -> usize { 42 }";
        let _ = ultra_dense_cache.get_or_highlight_with(
            normal_line,
            "rs",
            p,
            compute_code_line_highlights,
        );
        let normal_weight = ultra_dense_cache.retained_weight_bytes();
        assert!(normal_weight > 0);

        let tail_2040 = "1 ".repeat(2_040);
        for set_offset in [0usize, 2_000usize] {
            for i in set_offset..set_offset + 2_000 {
                let line = format!("{i} {tail_2040}");
                assert!(
                    line.len() <= MAX_CACHED_CODE_LINE_BYTES,
                    "test line must fit inside the 4 KiB source guard"
                );
                let res = ultra_dense_cache.get_or_highlight_with(
                    &line,
                    "rs",
                    p,
                    compute_code_line_highlights,
                );
                assert!(
                    res.highlights.len() > 2_000,
                    "expected >2,000 numeric spans, got {}",
                    res.highlights.len()
                );
            }
            assert_eq!(
                ultra_dense_cache.len(),
                1,
                "ultra-dense lines must be skipped without evicting normal entries"
            );
            assert_eq!(ultra_dense_cache.retained_weight_bytes(), normal_weight);
            assert!(
                ultra_dense_cache.retained_weight_bytes() <= ultra_dense_cache.max_weight_bytes()
            );
        }

        // 2. Admitted dense lines right at `MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE` across
        //    two distinct 2,000-line sets: retained span bytes across both generations
        //    must remain strictly bounded by `max_weight_bytes()` (`2 * 2 MiB = 4 MiB`).
        let mut admitted_cache = HighlightLineCache::default();
        let dense_tail = "1 ".repeat(MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE - 1);
        let set_a: Vec<String> = (0..2_000).map(|i| format!("{i} {dense_tail}")).collect();
        let set_b: Vec<String> = (2_000..4_000)
            .map(|i| format!("{i} {dense_tail}"))
            .collect();

        for set in [&set_a, &set_b, &set_a, &set_b] {
            for line in set {
                let res = admitted_cache.get_or_highlight_with(
                    line,
                    "rs",
                    p,
                    compute_code_line_highlights,
                );
                assert_eq!(res.highlights.len(), MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE);
                assert!(
                    admitted_cache.retained_weight_bytes() <= admitted_cache.max_weight_bytes(),
                    "retained weight {} exceeded budget {}",
                    admitted_cache.retained_weight_bytes(),
                    admitted_cache.max_weight_bytes()
                );
                assert!(admitted_cache.len() <= admitted_cache.max_entries());
            }
        }

        assert!(
            admitted_cache.retained_weight_bytes() > 0,
            "admitted dense lines should populate the cache up to the weight budget"
        );
        assert!(
            admitted_cache.retained_weight_bytes() <= admitted_cache.max_weight_bytes(),
            "retained weight {} exceeded budget {} after cycling both sets",
            admitted_cache.retained_weight_bytes(),
            admitted_cache.max_weight_bytes()
        );
        assert!(
            admitted_cache.len() < admitted_cache.max_entries(),
            "byte budget should rotate generations well before 2 * 2,048 dense lines accumulate"
        );

        // Most recently inserted dense line still hits the cache without recomputing.
        let last_line = set_b.last().expect("non-empty set_b");
        let mut calls = 0usize;
        let hit = admitted_cache.get_or_highlight_with(last_line, "rs", p, |l, lang, pal| {
            calls += 1;
            compute_code_line_highlights(l, lang, pal)
        });
        assert_eq!(calls, 0, "recent admitted dense line should hit the cache");
        assert_eq!(hit.highlights.len(), MAX_CACHED_HIGHLIGHT_SPANS_PER_LINE);

        // Theme switch clears retained weight back to a single newly inserted entry.
        let light = test_light_palette();
        let _ = admitted_cache.get_or_highlight_with(
            normal_line,
            "rs",
            light,
            compute_code_line_highlights,
        );
        assert_eq!(admitted_cache.len(), 1);
        assert_eq!(admitted_cache.retained_weight_bytes(), normal_weight);
    }
}
