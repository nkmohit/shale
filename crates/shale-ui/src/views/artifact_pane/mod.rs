//! Collapsible, resizable right-hand GPUI Artifact & Diff Side Pane.
//!
//! Renders extracted branch artifacts and ad-hoc code blocks 100% natively in
//! pure-Rust GPUI with zero WebView overhead:
//! - Syntax-highlighted code viewer with clickable 1-based line-number gutter
//! - Unified and side-by-side red/green diff renderer with hunk navigation
//! - Native Markdown, Mermaid vector diagram, sanitized SVG raster preview, and
//!   static sandboxed browser-launched HTML preview (via `AppCommand::PreviewArtifact`)
//! - Multi-turn revision switcher (`v1` ↔ `v2`), Copy, Save… (via `AppCommand`),
//!   and `Ask about selection` quoting directly into the composer input.

mod code_layout;
mod code_view;
mod diff_view;
mod highlight;
mod preview;
mod svg_preview;
#[cfg(test)]
mod tests;
mod toolbar;

use std::cell::RefCell;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClipboardItem, Context, FontWeight, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement as _, Role, Styled as _, Window, div, point, prelude::*, px,
};
use shale_core::{
    AppCommand, ArtifactHistory, ArtifactKind, ArtifactRevision, ConversationId, ConversationTree,
    DEFAULT_DIFF_CONTEXT_LINES, MessageId, NotificationLevel, build_side_by_side_hunks,
    format_line_quote, has_versions_on_other_branches,
};

use crate::state::{ArtifactPaneState, ArtifactViewMode};
use crate::theme::{ShalePalette, count_label};
use crate::views::a11y::{AccessRole, Orientation};
use crate::views::rich_blocks::BlockProgress;
use crate::views::{ArtifactCodeScrollKey, ShaleRootView};

pub(crate) use code_layout::ArtifactCodeLayoutCache;
use code_view::{ARTIFACT_CODE_KEY_SCROLL_STEP_PX, source_lines_text};
pub(crate) use highlight::clear_highlight_cache;
pub(crate) use svg_preview::SvgPreviewCache;
use toolbar::{ArtifactDropdownProps, ArtifactToolbarProps, default_view_mode_for_revision};

/// Shown when another branch holds versions of the opened artifact.
const OTHER_BRANCH_VERSIONS: &str =
    "Versions on this branch. Another branch has other versions of this artifact.";

/// What the search for versions on other branches depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OtherBranchKey {
    conversation_id: ConversationId,
    active_leaf: Option<MessageId>,
    message_count: usize,
    /// A reply on a branch in the background counts once it ends.
    is_generating_elsewhere: bool,
    artifact_id: String,
    version_count: usize,
    /// Length of the latest version. Its text decides only for an artifact without a file name,
    /// and it changes with every update of a stream. `None` stands for both cases that need no
    /// new search: a file name, and a reply that is not complete yet.
    latest_len: Option<usize>,
}

impl OtherBranchKey {
    fn new(
        tree: &ConversationTree,
        history: &ArtifactHistory,
        is_generating_elsewhere: bool,
    ) -> Self {
        let is_complete = |id| tree.get(id).is_some_and(|msg| !msg.status.is_in_progress());
        Self {
            conversation_id: tree.conversation().id,
            active_leaf: tree.conversation().active_leaf,
            message_count: tree.len(),
            is_generating_elsewhere,
            artifact_id: history.id.clone(),
            version_count: history.version_count(),
            latest_len: history
                .latest()
                .filter(|rev| history.filename.is_none() && is_complete(rev.message_id))
                .map(|rev| rev.byte_len),
        }
    }
}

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
        self.state.artifact_pane.clear_html_preview_state();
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
                    self.state.artifact_pane.clear_html_preview_state();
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
        self.state.artifact_pane.selected_artifact_id = Some(ad_hoc.id.clone());
        self.state.artifact_pane.ad_hoc_artifact = Some(ad_hoc);
        self.state.artifact_pane.selected_version_idx = 0;
        self.state.artifact_pane.view_mode = mode;
        self.state.artifact_pane.dropdown_open = false;
        self.state.artifact_pane.active_hunk_idx = 0;
        self.state.artifact_pane.clear_selection();
        self.state.artifact_pane.clear_html_preview_state();
        self.reset_artifact_code_scroll();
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
        self.state.artifact_pane.clear_html_preview_state();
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
                "Copied {} ({}) to clipboard.",
                rev.title,
                count_label(rev.line_count as u64, "line", "lines"),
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

    /// Emits [`AppCommand::PreviewArtifact`] to open the active HTML artifact in a
    /// sandboxed browser tab via `shale-app` (no disk or process I/O in `shale-ui`).
    ///
    /// Static preview (`allow_scripts: false`) is the safe default; scripts are only
    /// enabled when the user explicitly toggles them on for the current preview.
    /// When the active chat or preset is set to local only, stages an explicit warning
    /// confirmation before launching the browser.
    pub fn preview_active_html_artifact(&mut self, cx: &mut Context<Self>) {
        let Some((_, rev)) = self.state.active_artifact_revision() else {
            return;
        };
        if rev.kind != ArtifactKind::Html {
            return;
        }
        if self.state.local_network_only() {
            self.state.artifact_pane.pending_html_preview_confirm = Some(rev);
            cx.notify();
            return;
        }
        self.state.artifact_pane.pending_html_preview_confirm = None;
        let allow_scripts = self.state.artifact_pane.html_preview_allow_scripts;
        self.emit_command(AppCommand::PreviewArtifact {
            revision: rev,
            allow_scripts,
        });
        cx.notify();
    }

    /// Confirms a staged local-only HTML preview warning and emits
    /// [`AppCommand::PreviewArtifact`] only if the active revision still matches.
    pub fn confirm_html_artifact_preview(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.state.artifact_pane.pending_html_preview_confirm.take() else {
            return;
        };
        let Some((_, active)) = self.state.active_artifact_revision() else {
            cx.notify();
            return;
        };
        if active.kind == ArtifactKind::Html && html_preview_revisions_match(&pending, &active) {
            let allow_scripts = self.state.artifact_pane.html_preview_allow_scripts;
            self.emit_command(AppCommand::PreviewArtifact {
                revision: active,
                allow_scripts,
            });
        }
        cx.notify();
    }

    /// Cancels any staged local-only HTML preview warning.
    pub fn cancel_html_artifact_preview(&mut self, cx: &mut Context<Self>) {
        if self
            .state
            .artifact_pane
            .pending_html_preview_confirm
            .take()
            .is_some()
        {
            cx.notify();
        }
    }

    pub(super) fn cache_svg_preview(
        &self,
        key: svg_preview::SvgPreviewKey,
        state: svg_preview::SvgPreviewState,
        cx: &mut App,
    ) {
        let evicted = self.svg_preview_cache.borrow_mut().insert(key, state);
        if let Some(evicted) = evicted {
            cx.drop_image(evicted, None);
        }
    }

    pub(super) fn svg_preview(
        &self,
        rev: &ArtifactRevision,
        cx: &mut Context<Self>,
    ) -> svg_preview::SvgPreviewState {
        let key = svg_preview::SvgPreviewKey::new(
            rev.message_id,
            rev.version,
            rev.block_index,
            &rev.content,
        );
        if let Some(cached) = self.svg_preview_cache.borrow_mut().get(key) {
            return cached;
        }
        self.cache_svg_preview(key, svg_preview::SvgPreviewState::Loading, cx);
        let source = rev.content.clone();
        let renderer = cx.svg_renderer();
        let render = cx
            .background_executor()
            .spawn(async move { svg_preview::rasterize_svg_preview(&source, &renderer) });
        cx.spawn(async move |this, cx| {
            let result = render.await;
            let _ = this.update(cx, |this, cx| {
                this.cache_svg_preview(key, result, cx);
                cx.notify();
            });
        })
        .detach();
        svg_preview::SvgPreviewState::Loading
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

    /// Copies the selected source lines, each in full however long it is.
    /// Returns `false` when no line is selected.
    fn copy_selected_artifact_lines(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((first, last)) = self.state.artifact_pane.selected_line_range() else {
            return false;
        };
        let Some((_, rev)) = self.state.active_artifact_revision() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(source_lines_text(
            &rev.content,
            first,
            last,
        )));
        true
    }

    /// Scrolls the code viewer sideways for the left, right, Home and End keys.
    /// Returns `false` when the key is not one of these or no line is wider than the pane.
    fn scroll_artifact_code_sideways(&self, event: &KeyDownEvent) -> bool {
        // The function modifier is ignored, because some keyboards need it for Home and End.
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.shift || modifiers.platform {
            return false;
        }
        let scroll = RefCell::borrow(&self.artifact_code_scroll_handle.0);
        let max_x = scroll.base_handle.max_offset().x;
        if max_x <= px(0.) {
            return false;
        }
        let offset = scroll.base_handle.offset();
        let step = px(ARTIFACT_CODE_KEY_SCROLL_STEP_PX);
        let next_x = match event.keystroke.key.as_str() {
            "left" => offset.x + step,
            "right" => offset.x - step,
            "home" => px(0.),
            "end" => -max_x,
            _ => return false,
        };
        scroll
            .base_handle
            .set_offset(point(next_x.clamp(-max_x, px(0.)), offset.y));
        true
    }

    /// Resets the virtualized Artifact Pane code viewer scroll offset back to line 1.
    pub(crate) fn reset_artifact_code_scroll(&self) {
        let mut scroll = self.artifact_code_scroll_handle.0.borrow_mut();
        scroll.deferred_scroll_to_item = None;
        scroll.base_handle.set_offset(point(px(0.), px(0.)));
        // Emptying the list drops its position. The next frame fills it again.
        self.artifact_text_list_state.reset(0);
    }

    /// Synchronizes `artifact_code_scroll_key` with the active revision and resets
    /// the scroll offset whenever the user switches to a different artifact or revision.
    fn sync_artifact_code_scroll_key(&mut self, next_key: ArtifactCodeScrollKey) {
        if self.artifact_code_scroll_key != next_key {
            self.artifact_code_scroll_key = next_key;
            self.reset_artifact_code_scroll();
        }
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
            .role(AccessRole::Region)
            .aria_label("Artifact pane")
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
            .role(AccessRole::Splitter)
            .aria_label("Resize artifact pane")
            .aria_orientation(Orientation::Vertical)
            .aria_numeric_value(f64::from(effective_w))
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

        // Versions stay with their branch. Without this line, a regenerated reply that starts
        // again at v1 looks as if the earlier versions were lost.
        if let Some((history, _)) = &active_pair
            && self.has_other_branch_versions(history)
        {
            inner = inner.child(
                div()
                    .id("artifact-pane-other-branch-versions")
                    .test_support()
                    .role(Role::Note)
                    .aria_label(OTHER_BRANCH_VERSIONS)
                    .w_full()
                    .px(px(10.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(p.border)
                    .text_size(px(11.))
                    .text_color(p.muted_foreground)
                    .child(OTHER_BRANCH_VERSIONS),
            );
        }

        // Optional Artifact selector dropdown list
        if dropdown_open {
            inner = inner.child(self.render_artifact_dropdown(
                ArtifactDropdownProps {
                    branch_artifacts: &branch_artifacts,
                    active_id: active_pair.as_ref().map(|(h, _)| h.id.as_str()),
                    selector_focus: &selector_focus,
                    p,
                    mono: mono.clone(),
                },
                window,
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
                ArtifactToolbarProps {
                    rev: &rev,
                    clamped_idx,
                    view_mode,
                    can_diff,
                    hunk_count: hunks.len(),
                    active_hunk_idx,
                    selected_range,
                    p,
                    mono: mono.clone(),
                },
                cx,
            ));

            let (body_id, body) = match view_mode {
                ArtifactViewMode::Code => (
                    "artifact-code-view",
                    self.render_code_body(rev, selected_range, p, mono, window, cx),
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

    /// Progress of `rev`, which counts as streaming only while its message is generated.
    fn artifact_progress(&self, rev: &ArtifactRevision) -> BlockProgress {
        let is_streaming = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(rev.message_id))
            .is_some_and(|message| message.status.is_in_progress());
        BlockProgress::new(rev.closed, is_streaming)
    }

    /// Tells whether a branch that is not shown holds a version of `history`. The answer is
    /// kept, because finding it reads the messages of all other branches.
    fn has_other_branch_versions(&mut self, history: &ArtifactHistory) -> bool {
        let Some(tree) = self.state.active_tree.as_ref() else {
            return false;
        };
        let key = OtherBranchKey::new(tree, history, self.state.generating_branch().is_some());
        if let Some((known, answer)) = &self.other_branch_versions
            && *known == key
        {
            return *answer;
        }
        let answer = has_versions_on_other_branches(tree, history);
        self.other_branch_versions = Some((key, answer));
        answer
    }
}

pub(super) fn html_preview_revisions_match(a: &ArtifactRevision, b: &ArtifactRevision) -> bool {
    a.message_id == b.message_id
        && a.block_index == b.block_index
        && a.version == b.version
        && a.content == b.content
}
