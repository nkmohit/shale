//! Pure-Rust artifact extractor, multi-turn revision grouping, and diff helpers.
//!
//! Built on top of [`crate::diff`] and [`crate::markdown`], this module extracts
//! reviewable artifacts (named code fences, substantial code blocks, unified diffs,
//! HTML/SVG/Mermaid diagrams, structured configs, and Markdown documents) along an
//! active [`ConversationTree`] branch and groups successive revisions into
//! [`ArtifactHistory`] (`v1`, `v2`, …).

mod extract;
mod filename;
mod history;
mod matching;
#[cfg(test)]
mod tests;

pub use extract::{
    extract_branch_artifacts, extract_message_artifacts, extract_tree_artifacts,
    has_versions_on_other_branches,
};
pub use filename::sanitize_artifact_filename;
pub use history::{ArtifactHistory, ArtifactRevision};
pub use matching::MIN_REVISION_SIMILARITY_PERCENT;

/// Minimum line count for an unnamed plain-code fence to be auto-extracted into
/// the branch artifact list.
pub const MIN_SUBSTANTIAL_CODE_LINES: usize = 12;

/// Minimum line count for an unnamed structured config fence (`json`, `toml`, `yaml`)
/// or Markdown fence to be auto-extracted into the branch artifact list.
pub const MIN_STRUCTURED_BLOCK_LINES: usize = 6;

/// Default number of unchanged context lines around each collapsed diff hunk.
pub const DEFAULT_DIFF_CONTEXT_LINES: usize = 3;

/// Minimum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MIN_WIDTH: f32 = 360.0;

/// Maximum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MAX_WIDTH: f32 = 680.0;

/// Default width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_DEFAULT_WIDTH: f32 = 460.0;

/// Formats a quoted line range with filename/title and line numbers for insertion
/// into the chat composer (`Ask about selection`).
#[must_use]
pub fn format_line_quote(
    title: &str,
    language: Option<&str>,
    content: &str,
    start_line: usize,
    end_line: usize,
) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.is_empty() {
        return format!("Regarding `{title}`:\n");
    }
    let total = lines.len();
    let lo = start_line.clamp(1, total);
    let hi = end_line.clamp(lo, total);
    let selected = lines
        .get(lo - 1..hi)
        .map(|slice| {
            slice
                .iter()
                .map(|l| l.strip_suffix('\r').unwrap_or(l))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let lang = language.unwrap_or("");
    let range_label = if lo == hi {
        format!("L{lo}")
    } else {
        format!("L{lo}-L{hi}")
    };
    format!("Regarding `{title}` ({range_label}):\n```{lang}\n{selected}\n```\n")
}
