//! Versions of one artifact and the differences between them.

use serde::{Deserialize, Serialize};

use crate::diff::{
    ArtifactKind, DiffHunk, LineDiff, SideBySideHunk, build_side_by_side_hunks, collapse_hunks,
    compute_line_diff, detect_artifact_kind, parse_unified_diff,
};
use crate::ids::MessageId;

use super::extract::{
    build_artifact_title, count_artifact_lines, parse_info_lang_and_file, unnamed_artifact_id,
};
use super::filename::clean_artifact_filename;

/// One revision (`v1`, `v2`, …) of an extracted artifact along the active branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRevision {
    /// 1-based revision number within its [`ArtifactHistory`].
    pub version: usize,
    /// Message that produced this revision.
    pub message_id: MessageId,
    /// 0-based fenced block index within `message_id`.
    pub block_index: usize,
    /// Semantic artifact kind (`Code`, `Diff`, `Html`, `Svg`, `Mermaid`).
    pub kind: ArtifactKind,
    /// Normalized language tag (e.g. `"rust"`, `"json"`, `"markdown"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Optional filename parsed from fence info (e.g. `crates/foo.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Display title (filename when present, otherwise a descriptive label).
    pub title: String,
    /// Raw inner text of the fenced block.
    pub content: String,
    /// Line count of `content`.
    pub line_count: usize,
    /// UTF-8 byte length of `content`.
    pub byte_len: usize,
    /// `true` when the fenced block is complete (`false` while streaming).
    pub closed: bool,
    /// Inclusive UTF-8 byte start offset in the source message content.
    pub start: usize,
    /// Exclusive UTF-8 byte end offset in the source message content.
    pub end: usize,
}

impl ArtifactRevision {
    /// Returns `true` if this revision is a Markdown document (`md` / `markdown`).
    #[must_use]
    pub fn is_markdown(&self) -> bool {
        matches!(self.language.as_deref(), Some("md" | "markdown"))
    }

    /// Returns `true` if this revision has a rich preview mode beyond raw code
    /// (`Html`, `Svg`, `Mermaid`, or Markdown).
    #[must_use]
    pub fn supports_preview(&self) -> bool {
        matches!(
            self.kind,
            ArtifactKind::Html | ArtifactKind::Svg | ArtifactKind::Mermaid
        ) || self.is_markdown()
    }

    /// Returns a path-traversal-free default filename for saving this revision.
    ///
    /// It keeps the extension that the model chose. The engine applies
    /// [`sanitize_artifact_filename`] before it writes, and tells the user what that changed.
    #[must_use]
    pub fn suggested_filename(&self) -> String {
        clean_artifact_filename(
            self.filename.as_deref().unwrap_or(&self.title),
            self.language.as_deref(),
            self.kind,
        )
    }
}

/// Ordered revision history (`v1`, `v2`, …) for a single logical artifact along
/// the active conversation branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactHistory {
    /// Stable grouping identifier within the active branch.
    pub id: String,
    /// Display title (usually the filename or descriptive kind/language label).
    pub title: String,
    /// Semantic kind of the latest revision.
    pub kind: ArtifactKind,
    /// Language tag of the latest revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Optional filename of the latest revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Revisions ordered chronologically (`v1` at index 0, latest at last index).
    pub revisions: Vec<ArtifactRevision>,
}

impl ArtifactHistory {
    /// Creates a single-revision ad-hoc [`ArtifactHistory`] (for example when opening
    /// a short code block directly via the message's `Open in Pane` action).
    #[must_use]
    pub fn from_ad_hoc(
        message_id: MessageId,
        block_index: usize,
        fence_info: Option<&str>,
        content: &str,
        closed: bool,
    ) -> Self {
        let (language, filename) = parse_info_lang_and_file(fence_info);
        let kind = detect_artifact_kind(fence_info, content);
        let line_count = count_artifact_lines(content);
        let title = build_artifact_title(kind, language.as_deref(), filename.as_deref());
        let id = format!("adhoc:{}:{block_index}", message_id.as_uuid());

        let revision = ArtifactRevision {
            version: 1,
            message_id,
            block_index,
            kind,
            language: language.clone(),
            filename: filename.clone(),
            title: title.clone(),
            content: content.to_owned(),
            line_count,
            byte_len: content.len(),
            closed,
            start: 0,
            end: content.len(),
        };

        Self {
            id,
            title,
            kind,
            language,
            filename,
            revisions: vec![revision],
        }
    }

    /// Returns the total number of revisions in this artifact history.
    #[must_use]
    pub fn version_count(&self) -> usize {
        self.revisions.len()
    }

    /// Returns the index of the revision that carried `id` while it was an artifact of its own.
    ///
    /// An unnamed block of a reply that is still being generated has its own artifact and
    /// joins an earlier one, if it is similar, once the reply ends.
    #[must_use]
    pub fn revision_index_for_unnamed_id(&self, id: &str) -> Option<usize> {
        self.revisions
            .iter()
            .position(|rev| unnamed_artifact_id(rev.message_id, rev.block_index) == id)
    }

    /// Returns the latest revision, if any.
    #[must_use]
    pub fn latest(&self) -> Option<&ArtifactRevision> {
        self.revisions.last()
    }

    /// Returns the revision at 0-based `index` (clamped or exact).
    #[must_use]
    pub fn revision(&self, index: usize) -> Option<&ArtifactRevision> {
        self.revisions.get(index)
    }

    /// Returns `true` when unified/split diff views are available for `version_idx`
    /// (either this revision is itself a `Diff` block, or it has a previous revision).
    #[must_use]
    pub fn can_diff(&self, version_idx: usize) -> bool {
        let Some(rev) = self.revision(version_idx) else {
            return false;
        };
        rev.kind == ArtifactKind::Diff || version_idx > 0
    }

    /// Computes a line diff between `from_idx` and `to_idx`.
    #[must_use]
    pub fn diff_between(&self, from_idx: usize, to_idx: usize) -> Option<LineDiff> {
        let from = self.revisions.get(from_idx)?;
        let to = self.revisions.get(to_idx)?;
        Some(compute_line_diff(&from.content, &to.content))
    }

    /// Computes a line diff from `version_idx - 1` to `version_idx`.
    #[must_use]
    pub fn diff_from_previous(&self, version_idx: usize) -> Option<LineDiff> {
        if version_idx == 0 {
            return None;
        }
        self.diff_between(version_idx - 1, version_idx)
    }

    /// Returns collapsed unified [`DiffHunk`]s for `version_idx`.
    ///
    /// If the revision is itself a [`ArtifactKind::Diff`] block, its unified patch
    /// text is parsed directly with [`parse_unified_diff`]. Otherwise, if a previous
    /// revision exists, a client-side Myers/LCS diff against `v(n-1)` is computed
    /// and collapsed with `context_lines`.
    #[must_use]
    pub fn hunks_for_revision(&self, version_idx: usize, context_lines: usize) -> Vec<DiffHunk> {
        let Some(rev) = self.revision(version_idx) else {
            return Vec::new();
        };
        if rev.kind == ArtifactKind::Diff {
            return parse_unified_diff(&rev.content);
        }
        let Some(line_diff) = self.diff_from_previous(version_idx) else {
            return Vec::new();
        };
        collapse_hunks(&line_diff.lines, context_lines)
    }

    /// Returns aligned [`SideBySideHunk`]s for split diff rendering of `version_idx`.
    #[must_use]
    pub fn side_by_side_hunks_for_revision(
        &self,
        version_idx: usize,
        context_lines: usize,
    ) -> Vec<SideBySideHunk> {
        let hunks = self.hunks_for_revision(version_idx, context_lines);
        build_side_by_side_hunks(&hunks)
    }
}
