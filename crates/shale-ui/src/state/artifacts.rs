//! The artifact pane: its artifacts, versions, view modes and diff hunks.

use shale_core::{
    ArtifactHistory, ArtifactRevision, DEFAULT_DIFF_CONTEXT_LINES, extract_tree_artifacts,
};

use shale_core::artifact::{
    ARTIFACT_PANE_DEFAULT_WIDTH, ARTIFACT_PANE_MAX_WIDTH, ARTIFACT_PANE_MIN_WIDTH,
};

use super::ShaleUiState;

/// Active presentation mode inside the right-hand Artifact / Diff Side Pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactViewMode {
    /// Syntax-highlighted source view with clickable 1-based line gutter.
    #[default]
    Code,
    /// Unified red/green hunk diff with dual old/new line-number gutters.
    UnifiedDiff,
    /// Aligned two-column side-by-side diff view.
    SplitDiff,
    /// Native GPUI rich preview (Markdown, Mermaid vector diagram, HTML/SVG summary).
    Preview,
}

/// Interactive state for the collapsible, resizable right-hand Artifact / Diff Side Pane.
#[derive(Debug, Clone)]
pub struct ArtifactPaneState {
    pub open: bool,
    pub width_px: f32,
    pub selected_artifact_id: Option<String>,
    /// Single-revision fallback when opening an ad-hoc short code block directly via `Open in Pane`.
    pub ad_hoc_artifact: Option<ArtifactHistory>,
    /// 0-based revision index within the active [`ArtifactHistory`].
    pub selected_version_idx: usize,
    pub view_mode: ArtifactViewMode,
    pub dropdown_open: bool,
    pub active_hunk_idx: usize,
    /// Optional 1-based line selection range for `Ask about selection`.
    pub selection_start_line: Option<usize>,
    pub selection_end_line: Option<usize>,
    /// Whether the right Inspector was auto-collapsed when opening the pane on `< 1280px` viewports.
    pub restore_inspector_on_close: bool,
    /// Active drag resize anchor `(start_mouse_x, start_width_px)` when dragging the left border handle.
    pub resizing_anchor: Option<(f32, f32)>,
    /// HTML artifact revision awaiting confirmation before opening in the browser
    /// while the active chat or preset is set to local only.
    pub pending_html_preview_confirm: Option<ArtifactRevision>,
    /// Explicit per-preview opt-in to enable `sandbox="allow-scripts"` when opening
    /// an HTML artifact in the browser, bound to the exact revision and content
    /// approved by the user. Always defaults to `None` (static preview) and resets
    /// whenever the active artifact, revision, content, view mode, or chat changes.
    pub html_preview_allow_scripts: Option<ArtifactRevision>,
}

impl Default for ArtifactPaneState {
    fn default() -> Self {
        Self {
            open: false,
            width_px: ARTIFACT_PANE_DEFAULT_WIDTH,
            selected_artifact_id: None,
            ad_hoc_artifact: None,
            selected_version_idx: 0,
            view_mode: ArtifactViewMode::Code,
            dropdown_open: false,
            active_hunk_idx: 0,
            selection_start_line: None,
            selection_end_line: None,
            restore_inspector_on_close: false,
            resizing_anchor: None,
            pending_html_preview_confirm: None,
            html_preview_allow_scripts: None,
        }
    }
}

impl ArtifactPaneState {
    /// Selects a 1-based line (or extends the range when `extend` is true).
    pub fn select_line(&mut self, line_no: usize, extend: bool) {
        let line = line_no.max(1);
        if extend {
            if let Some(start) = self.selection_start_line {
                self.selection_end_line = Some(line);
                let _ = start;
            } else {
                self.selection_start_line = Some(line);
                self.selection_end_line = Some(line);
            }
        } else if self.selection_start_line == Some(line) && self.selection_end_line == Some(line) {
            self.selection_start_line = None;
            self.selection_end_line = None;
        } else {
            self.selection_start_line = Some(line);
            self.selection_end_line = Some(line);
        }
    }

    /// Returns the normalized `(lo, hi)` 1-based inclusive line selection range, if any.
    #[must_use]
    pub fn selected_line_range(&self) -> Option<(usize, usize)> {
        let a = self.selection_start_line?;
        let b = self.selection_end_line.unwrap_or(a);
        Some((a.min(b), a.max(b)))
    }

    /// Clears the current line selection.
    pub fn clear_selection(&mut self) {
        self.selection_start_line = None;
        self.selection_end_line = None;
    }

    /// Returns `true` when two HTML artifact revisions identify the exact same
    /// message, code block, version, and HTML content.
    #[must_use]
    pub fn html_preview_revisions_match(a: &ArtifactRevision, b: &ArtifactRevision) -> bool {
        a.message_id == b.message_id
            && a.block_index == b.block_index
            && a.version == b.version
            && a.content == b.content
    }

    /// Returns `true` only when scripts have been explicitly enabled for the exact
    /// `revision` (matching message, block, version, and HTML content).
    #[must_use]
    pub fn allows_html_preview_scripts_for(&self, revision: &ArtifactRevision) -> bool {
        self.html_preview_allow_scripts
            .as_ref()
            .is_some_and(|approved| Self::html_preview_revisions_match(approved, revision))
    }

    /// Clears any staged HTML preview confirmation and resets script opt-in back
    /// to the safe static default.
    pub fn clear_html_preview_state(&mut self) {
        self.pending_html_preview_confirm = None;
        self.html_preview_allow_scripts = None;
    }

    /// Clamps and updates the pane width in logical pixels (`360px..=680px`).
    pub fn set_width(&mut self, width: f32) {
        if width.is_finite() {
            self.width_px = width.clamp(ARTIFACT_PANE_MIN_WIDTH, ARTIFACT_PANE_MAX_WIDTH);
        }
    }

    /// Resets conversation-scoped artifact selection state while preserving user
    /// layout preferences (`open`, `width_px`, `restore_inspector_on_close`).
    pub fn reset_for_conversation_change(&mut self) {
        self.selected_artifact_id = None;
        self.ad_hoc_artifact = None;
        self.selected_version_idx = 0;
        self.view_mode = ArtifactViewMode::Code;
        self.dropdown_open = false;
        self.active_hunk_idx = 0;
        self.clear_selection();
        self.resizing_anchor = None;
        self.clear_html_preview_state();
    }

    /// Clamps a stored [`ArtifactViewMode`] to a mode supported by the active revision,
    /// falling back to [`ArtifactViewMode::Code`] when diff or preview is unavailable.
    #[must_use]
    pub fn effective_view_mode(
        stored: ArtifactViewMode,
        can_diff: bool,
        can_preview: bool,
    ) -> ArtifactViewMode {
        match stored {
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff if !can_diff => {
                ArtifactViewMode::Code
            }
            ArtifactViewMode::Preview if !can_preview => ArtifactViewMode::Code,
            other => other,
        }
    }
}

impl ShaleUiState {
    /// Extracts all reviewable artifacts along the active conversation branch.
    #[must_use]
    pub fn branch_artifacts(&self) -> Vec<ArtifactHistory> {
        let Some(tree) = self.active_tree.as_ref() else {
            return Vec::new();
        };
        extract_tree_artifacts(tree)
    }

    /// Resolves the active [`ArtifactHistory`] from a precomputed branch artifact list,
    /// avoiding redundant tree scans during rendering.
    #[must_use]
    pub fn active_artifact_in(&self, branch: &[ArtifactHistory]) -> Option<ArtifactHistory> {
        if let Some(ref target_id) = self.artifact_pane.selected_artifact_id {
            if let Some(found) = branch.iter().find(|h| h.id == *target_id) {
                return Some(found.clone());
            }
            if let Some(ref ad_hoc) = self.artifact_pane.ad_hoc_artifact
                && ad_hoc.id == *target_id
            {
                return Some(ad_hoc.clone());
            }
        }
        if let Some(ref ad_hoc) = self.artifact_pane.ad_hoc_artifact {
            return Some(ad_hoc.clone());
        }
        branch.last().cloned()
    }

    /// Returns the currently selected [`ArtifactHistory`] for the side pane,
    /// falling back to the ad-hoc opened block or the latest branch artifact.
    #[must_use]
    pub fn active_artifact(&self) -> Option<ArtifactHistory> {
        let branch = self.branch_artifacts();
        self.active_artifact_in(&branch)
    }

    /// Resolves the active [`ArtifactHistory`] paired with its clamped selected
    /// [`ArtifactRevision`] from a precomputed branch artifact list.
    #[must_use]
    pub fn active_artifact_revision_in(
        &self,
        branch: &[ArtifactHistory],
    ) -> Option<(ArtifactHistory, ArtifactRevision)> {
        let history = self.active_artifact_in(branch)?;
        if history.revisions.is_empty() {
            return None;
        }
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let rev = history.revisions.get(idx)?.clone();
        Some((history, rev))
    }

    /// Returns the active [`ArtifactHistory`] paired with its clamped selected [`ArtifactRevision`].
    #[must_use]
    pub fn active_artifact_revision(&self) -> Option<(ArtifactHistory, ArtifactRevision)> {
        let branch = self.branch_artifacts();
        self.active_artifact_revision_in(&branch)
    }

    /// Keeps the pane on the opened snippet when its artifact was joined to an earlier one.
    ///
    /// An unnamed block has its own artifact while its reply is generated and can become a
    /// revision of an earlier artifact when the reply ends.
    pub(super) fn follow_joined_artifact(&mut self) {
        let Some(target_id) = self.artifact_pane.selected_artifact_id.as_deref() else {
            return;
        };
        let branch = self.branch_artifacts();
        if branch.iter().any(|h| h.id == target_id) {
            return;
        }
        let joined = branch.iter().find_map(|h| {
            h.revision_index_for_unnamed_id(target_id)
                .map(|idx| (h.id.clone(), idx))
        });
        if let Some((id, idx)) = joined {
            self.artifact_pane.selected_artifact_id = Some(id);
            self.artifact_pane.selected_version_idx = idx;
        }
    }

    /// Reconciles Artifact Pane selection and view mode after a branch switch or
    /// same-conversation reload so stale ad-hoc blocks, line selections, revision
    /// indices, or unsupported view modes never persist.
    pub fn reconcile_artifact_pane_for_active_branch(&mut self) {
        self.artifact_pane.ad_hoc_artifact = None;
        self.artifact_pane.dropdown_open = false;
        self.artifact_pane.active_hunk_idx = 0;
        self.artifact_pane.clear_selection();
        self.artifact_pane.clear_html_preview_state();
        self.follow_joined_artifact();

        let branch = self.branch_artifacts();
        if let Some(ref target_id) = self.artifact_pane.selected_artifact_id
            && !branch.iter().any(|h| h.id == *target_id)
        {
            self.artifact_pane.selected_artifact_id = None;
            self.artifact_pane.selected_version_idx = 0;
        }

        if let Some((history, rev)) = self.active_artifact_revision_in(&branch) {
            let clamped_idx = self
                .artifact_pane
                .selected_version_idx
                .min(history.revisions.len().saturating_sub(1));
            self.artifact_pane.selected_version_idx = clamped_idx;
            let can_diff = history.can_diff(clamped_idx);
            self.artifact_pane.view_mode = ArtifactPaneState::effective_view_mode(
                self.artifact_pane.view_mode,
                can_diff,
                rev.supports_preview(),
            );
        } else {
            self.artifact_pane.selected_version_idx = 0;
            self.artifact_pane.view_mode = ArtifactViewMode::Code;
        }
    }

    /// Cycles the Artifact Pane view mode across the modes supported by the active revision.
    pub fn cycle_artifact_view_mode(&mut self) {
        let Some((history, rev)) = self.active_artifact_revision() else {
            return;
        };
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let can_diff = history.can_diff(idx);
        let can_preview = rev.supports_preview();

        let mut modes = vec![ArtifactViewMode::Code];
        if can_diff {
            modes.push(ArtifactViewMode::UnifiedDiff);
            modes.push(ArtifactViewMode::SplitDiff);
        }
        if can_preview {
            modes.push(ArtifactViewMode::Preview);
        }

        let current_pos = modes
            .iter()
            .position(|m| *m == self.artifact_pane.view_mode)
            .unwrap_or(0);
        let next_pos = (current_pos + 1) % modes.len();
        if let Some(&next) = modes.get(next_pos) {
            self.artifact_pane.view_mode = next;
            self.artifact_pane.active_hunk_idx = 0;
            self.artifact_pane.clear_html_preview_state();
        }
    }

    /// Moves to the previous (`delta < 0`) or next (`delta > 0`) revision of the active artifact.
    pub fn step_artifact_version(&mut self, delta: isize) {
        let Some(history) = self.active_artifact() else {
            return;
        };
        let count = history.revisions.len();
        if count <= 1 {
            return;
        }
        let cur = self
            .artifact_pane
            .selected_version_idx
            .min(count.saturating_sub(1));
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize)
                .min(count.saturating_sub(1))
        };
        self.artifact_pane.selected_version_idx = next;
        self.artifact_pane.active_hunk_idx = 0;
        self.artifact_pane.clear_selection();
        self.artifact_pane.clear_html_preview_state();
        if matches!(
            self.artifact_pane.view_mode,
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff
        ) && !history.can_diff(next)
        {
            self.artifact_pane.view_mode = ArtifactViewMode::Code;
        }
    }

    /// Steps to the previous (`delta < 0`) or next (`delta > 0`) diff hunk in the active artifact.
    pub fn step_diff_hunk(&mut self, delta: isize) {
        let Some((history, _)) = self.active_artifact_revision() else {
            return;
        };
        let idx = self
            .artifact_pane
            .selected_version_idx
            .min(history.revisions.len().saturating_sub(1));
        let hunks = history.hunks_for_revision(idx, DEFAULT_DIFF_CONTEXT_LINES);
        if hunks.is_empty() {
            self.artifact_pane.active_hunk_idx = 0;
            return;
        }
        let last = hunks.len().saturating_sub(1);
        let cur = self.artifact_pane.active_hunk_idx.min(last);
        self.artifact_pane.active_hunk_idx = if delta < 0 {
            if cur == 0 { last } else { cur - 1 }
        } else if cur >= last {
            0
        } else {
            cur + 1
        };
    }
}
