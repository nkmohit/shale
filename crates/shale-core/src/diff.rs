//! Pure-Rust Myers/LCS line-diff engine, unified & side-by-side aligned rows,
//! hunk collapsing, unified diff parser, and fenced artifact kind detection.
//!
//! Uses linear-space Myers divide-and-conquer (`O(N + M)` memory) with common
//! prefix/suffix trimming and bounded fallback limits so multi-thousand-line
//! diffs finish in milliseconds without panicking or excessive memory usage.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::markdown::{MarkdownBlockKind, split_markdown_blocks};

/// Maximum combined trimmed line count before falling back to a linear replace script.
pub const MAX_MYERS_COMBINED_LINES: usize = 20_000;

/// Maximum per-subproblem half edit distance in Myers middle-snake search before fallback.
const MAX_MYERS_HALF_DISTANCE: usize = 2_500;

/// A single line in a line-oriented diff script with 1-based line coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiffLine {
    /// Line unchanged in both old and new texts.
    Equal {
        old_line: usize,
        new_line: usize,
        content: String,
    },
    /// Line inserted in the new text.
    Added { new_line: usize, content: String },
    /// Line removed from the old text.
    Removed { old_line: usize, content: String },
}

impl DiffLine {
    /// Returns the line text without its trailing newline.
    #[must_use]
    pub fn content(&self) -> &str {
        match self {
            Self::Equal { content, .. }
            | Self::Added { content, .. }
            | Self::Removed { content, .. } => content,
        }
    }

    /// Returns the 1-based line number in the old text, if applicable.
    #[must_use]
    pub const fn old_line(&self) -> Option<usize> {
        match self {
            Self::Equal { old_line, .. } | Self::Removed { old_line, .. } => Some(*old_line),
            Self::Added { .. } => None,
        }
    }

    /// Returns the 1-based line number in the new text, if applicable.
    #[must_use]
    pub const fn new_line(&self) -> Option<usize> {
        match self {
            Self::Equal { new_line, .. } | Self::Added { new_line, .. } => Some(*new_line),
            Self::Removed { .. } => None,
        }
    }

    /// Returns the standard unified-diff marker character (`' '`, `'+'`, or `'-'`).
    #[must_use]
    pub const fn marker(&self) -> char {
        match self {
            Self::Equal { .. } => ' ',
            Self::Added { .. } => '+',
            Self::Removed { .. } => '-',
        }
    }

    /// Returns `true` for [`DiffLine::Added`] and [`DiffLine::Removed`].
    #[must_use]
    pub const fn is_change(&self) -> bool {
        !matches!(self, Self::Equal { .. })
    }
}

/// Summary statistics for a computed line diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DiffStats {
    pub equal: usize,
    pub added: usize,
    pub removed: usize,
}

impl DiffStats {
    /// Returns `true` when both inputs are identical (zero additions and removals).
    #[must_use]
    pub const fn is_empty_diff(&self) -> bool {
        self.added == 0 && self.removed == 0
    }
}

/// Complete line-diff computation output including summary counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineDiff {
    pub lines: Vec<DiffLine>,
    pub stats: DiffStats,
    /// `true` if input size or edit distance exceeded Myers bounds and used linear fallback.
    pub used_fallback: bool,
}

/// A collapsed unified-diff hunk with standard `@@ -old_start,old_count +new_start,new_count @@` metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<DiffLine>,
}

impl DiffHunk {
    /// Formats the canonical unified-diff hunk header (`@@ -a,b +c,d @@`).
    #[must_use]
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_count, self.new_start, self.new_count
        )
    }
}

/// Cell classification inside one column of a [`SideBySideRow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideCellKind {
    Equal,
    Removed,
    Added,
}

/// One side (left/old or right/new) of an aligned side-by-side diff row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideCell {
    pub line_number: usize,
    pub kind: SideCellKind,
    pub content: String,
}

/// A single aligned row for split/side-by-side diff rendering.
///
/// Adjacent removal/addition runs are paired horizontally on the same rows so
/// modified lines line up cleanly, with `None` padding the shorter side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideBySideRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<SideCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<SideCell>,
}

/// A collapsed hunk pre-aligned into side-by-side rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideBySideHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub rows: Vec<SideBySideRow>,
}

impl SideBySideHunk {
    /// Formats the canonical unified-diff hunk header (`@@ -a,b +c,d @@`).
    #[must_use]
    pub fn header(&self) -> String {
        format!(
            "@@ -{},{} +{},{} @@",
            self.old_start, self.old_count, self.new_start, self.new_count
        )
    }
}

/// Semantic kind of a fenced Markdown artifact block for side-pane preview routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Html,
    Svg,
    Mermaid,
    Diff,
    Code,
}

impl ArtifactKind {
    /// Returns `true` when the artifact has a dedicated visual/diff preview beyond plain code.
    #[must_use]
    pub const fn supports_rich_preview(&self) -> bool {
        matches!(self, Self::Html | Self::Svg | Self::Mermaid | Self::Diff)
    }
}

/// A fenced block extracted from Markdown text with detected [`ArtifactKind`] metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedArtifact {
    /// Classified artifact type (HTML, SVG, Mermaid, Diff, or Code).
    pub kind: ArtifactKind,
    /// Normalized language tag without filename suffix (e.g. `"rust"`, `"mermaid"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Optional filename parsed from info strings like `rust:crates/foo.rs` or `html:index.html`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Inner body of the fenced block (excluding opening and closing fence lines).
    pub content: String,
    /// Number of lines in `content`.
    pub line_count: usize,
    /// `true` if the fenced block has a matching closing delimiter.
    pub closed: bool,
    /// UTF-8 byte range of the full fenced block in the original Markdown source.
    pub start: usize,
    /// Exclusive UTF-8 byte end offset in the original Markdown source.
    pub end: usize,
}

impl DetectedArtifact {
    /// Returns the half-open UTF-8 byte range in the source Markdown.
    #[must_use]
    pub const fn byte_range(&self) -> Range<usize> {
        self.start..self.end
    }
}

/// Computes a minimal line-by-line diff between `old` and `new` using linear-space Myers LCS.
#[must_use]
pub fn compute_line_diff(old: &str, new: &str) -> LineDiff {
    let old_lines = split_diff_lines(old);
    let new_lines = split_diff_lines(new);

    let mut ops = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    let used_fallback = myers_diff_slices(&old_lines, &new_lines, &mut ops);

    let mut lines = Vec::with_capacity(ops.len());
    let mut stats = DiffStats::default();
    let mut old_no = 1usize;
    let mut new_no = 1usize;

    for op in ops {
        match op {
            RawOp::Equal(idx) => {
                let text = old_lines.get(idx).copied().unwrap_or("");
                lines.push(DiffLine::Equal {
                    old_line: old_no,
                    new_line: new_no,
                    content: text.to_owned(),
                });
                old_no += 1;
                new_no += 1;
                stats.equal += 1;
            }
            RawOp::Removed(idx) => {
                let text = old_lines.get(idx).copied().unwrap_or("");
                lines.push(DiffLine::Removed {
                    old_line: old_no,
                    content: text.to_owned(),
                });
                old_no += 1;
                stats.removed += 1;
            }
            RawOp::Added(idx) => {
                let text = new_lines.get(idx).copied().unwrap_or("");
                lines.push(DiffLine::Added {
                    new_line: new_no,
                    content: text.to_owned(),
                });
                new_no += 1;
                stats.added += 1;
            }
        }
    }

    LineDiff {
        lines,
        stats,
        used_fallback,
    }
}

/// Collapses unchanged context runs in `lines` into standard unified [`DiffHunk`]s,
/// keeping up to `context_lines` unchanged lines before and after each modified region.
///
/// Adjacent hunks whose context windows touch or overlap are merged into one hunk.
#[must_use]
pub fn collapse_hunks(lines: &[DiffLine], context_lines: usize) -> Vec<DiffHunk> {
    let change_indices: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| line.is_change().then_some(idx))
        .collect();

    if change_indices.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(context_lines);
        let end = idx
            .saturating_add(context_lines)
            .saturating_add(1)
            .min(lines.len());
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            ranges.push((start, end));
        }
    }

    let mut hunks = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        let Some(slice) = lines.get(start..end) else {
            continue;
        };
        hunks.push(build_hunk_from_slice(slice, lines, start));
    }
    hunks
}

/// Formats a complete unified diff string with `---`/`+++` headers and collapsed `@@` hunks.
///
/// Returns an empty string when `old` and `new` have identical line contents.
#[must_use]
pub fn format_unified_diff(
    old_label: &str,
    new_label: &str,
    old: &str,
    new: &str,
    context_lines: usize,
) -> String {
    let diff = compute_line_diff(old, new);
    let hunks = collapse_hunks(&diff.lines, context_lines);
    if hunks.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    out.push_str("--- ");
    out.push_str(old_label);
    out.push('\n');
    out.push_str("+++ ");
    out.push_str(new_label);
    out.push('\n');

    for hunk in &hunks {
        out.push_str(&hunk.header());
        out.push('\n');
        for line in &hunk.lines {
            out.push(line.marker());
            out.push_str(line.content());
            out.push('\n');
        }
    }

    out
}

/// Parses a unified diff text into [`DiffHunk`]s without panicking on malformed or
/// truncated streaming diffs.
///
/// Also accepts the looser patches LLMs commonly write: `@@` headers without line
/// ranges, file sections and whole patches without any `@@` header, and headers whose
/// counts promise more lines than follow. Hunks without ranges are numbered from line 1,
/// relative to the start of the hunk.
#[must_use]
pub fn parse_unified_diff(patch: &str) -> Vec<DiffHunk> {
    let lines = split_diff_lines(patch);
    let hunks = parse_patch_hunks(&lines, false);
    if !hunks.is_empty() {
        return hunks;
    }

    // No recognizable structure at all: still show bare `+`/`-` lines as changes.
    let mut fallback = parse_patch_hunks(&lines, true);
    fallback.retain(|hunk| hunk.lines.iter().any(DiffLine::is_change));
    fallback
}

/// Parses the hunks in `lines`. With `headerless`, `+`/`-`/context lines open a hunk
/// anywhere; otherwise they do so only directly after a file header.
fn parse_patch_hunks(lines: &[&str], headerless: bool) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current: Option<OpenHunk> = None;
    // Whether a body line outside any hunk starts one. File headers set this so that a
    // file section without an `@@` line is not dropped.
    let mut body_opens_hunk = headerless;
    let mut idx = 0usize;

    while let Some(&line) = lines.get(idx) {
        let following = lines.get(idx + 1..).unwrap_or(&[]);
        idx += 1;

        let opened = parse_hunk_header(line)
            .map(OpenHunk::ranged)
            .or_else(|| is_rangeless_hunk_header(line).then(OpenHunk::rangeless));
        if let Some(opened) = opened {
            hunks.extend(current.replace(opened).and_then(OpenHunk::finish));
            continue;
        }

        if line.starts_with("\\ No newline at end of file") {
            continue;
        }
        if is_file_header_pair(line, following, current.as_ref()) {
            hunks.extend(current.take().and_then(OpenHunk::finish));
            body_opens_hunk = true;
            idx += 1; // The `+++ ` line belongs to this header.
            continue;
        }
        if let Some(marker) = line.strip_prefix("*** ")
            && is_apply_patch_marker(marker)
        {
            hunks.extend(current.take().and_then(OpenHunk::finish));
            body_opens_hunk = headerless || !marker.starts_with("End ");
            continue;
        }
        // Only treat a lone `--- ` / `+++ ` as a file header once the hunk's expected old
        // and new line counts are satisfied so genuine deleted `-- ...` or added
        // `++ ...` lines inside a hunk are preserved.
        let hunk_complete = current.as_ref().is_some_and(OpenHunk::is_complete);
        if line.starts_with("diff --git ")
            || (hunk_complete && (line.starts_with("--- ") || line.starts_with("+++ ")))
        {
            hunks.extend(current.take().and_then(OpenHunk::finish));
            body_opens_hunk = headerless;
            continue;
        }

        if current.is_none() && body_opens_hunk && line.starts_with([' ', '+', '-']) {
            current = Some(OpenHunk::rangeless());
        }
        if let Some(hunk) = current.as_mut() {
            hunk.push_body_line(line);
        }
    }

    hunks.extend(current.and_then(OpenHunk::finish));
    hunks
}

/// A hunk whose body is still being read by [`parse_patch_hunks`].
struct OpenHunk {
    hunk: DiffHunk,
    /// `false` when the patch gave no line ranges, so counts come from the body.
    has_ranges: bool,
    old_cursor: usize,
    new_cursor: usize,
    /// Lines the header still promises (`usize::MAX`, so never satisfied, without ranges).
    old_remaining: usize,
    new_remaining: usize,
    /// Completely empty raw lines at the end of the body so far, kept as blank context.
    trailing_empty_lines: usize,
}

impl OpenHunk {
    fn ranged((old_start, old_count, new_start, new_count): (usize, usize, usize, usize)) -> Self {
        Self {
            hunk: DiffHunk {
                old_start,
                old_count,
                new_start,
                new_count,
                lines: Vec::new(),
            },
            has_ranges: true,
            old_cursor: old_start.max(1),
            new_cursor: new_start.max(1),
            old_remaining: old_count,
            new_remaining: new_count,
            trailing_empty_lines: 0,
        }
    }

    fn rangeless() -> Self {
        Self {
            has_ranges: false,
            ..Self::ranged((1, usize::MAX, 1, usize::MAX))
        }
    }

    const fn is_complete(&self) -> bool {
        self.old_remaining == 0 && self.new_remaining == 0
    }

    fn push_body_line(&mut self, line: &str) {
        if let Some(rest) = line.strip_prefix(' ') {
            self.push_context(rest);
            self.trailing_empty_lines = 0;
        } else if let Some(rest) = line.strip_prefix('+') {
            self.hunk.lines.push(DiffLine::Added {
                new_line: self.new_cursor,
                content: rest.to_owned(),
            });
            self.new_cursor = self.new_cursor.saturating_add(1);
            self.new_remaining = self.new_remaining.saturating_sub(1);
            self.trailing_empty_lines = 0;
        } else if let Some(rest) = line.strip_prefix('-') {
            self.hunk.lines.push(DiffLine::Removed {
                old_line: self.old_cursor,
                content: rest.to_owned(),
            });
            self.old_cursor = self.old_cursor.saturating_add(1);
            self.old_remaining = self.old_remaining.saturating_sub(1);
            self.trailing_empty_lines = 0;
        } else if line.is_empty() && self.old_remaining > 0 && self.new_remaining > 0 {
            // Some editors strip the leading space on blank context lines.
            self.push_context("");
            self.trailing_empty_lines += 1;
        }
    }

    fn push_context(&mut self, content: &str) {
        self.hunk.lines.push(DiffLine::Equal {
            old_line: self.old_cursor,
            new_line: self.new_cursor,
            content: content.to_owned(),
        });
        self.old_cursor = self.old_cursor.saturating_add(1);
        self.new_cursor = self.new_cursor.saturating_add(1);
        self.old_remaining = self.old_remaining.saturating_sub(1);
        self.new_remaining = self.new_remaining.saturating_sub(1);
    }

    /// Closes the hunk, or returns `None` for a hunk without ranges and without a body
    /// (apply_patch stacks headers such as `@@ class A` and `@@ def f():`).
    fn finish(mut self) -> Option<DiffHunk> {
        if !self.is_complete() {
            // Without matching counts to vouch for them, empty lines at the end separate
            // sections of the patch rather than being context.
            let kept = self
                .hunk
                .lines
                .len()
                .saturating_sub(self.trailing_empty_lines);
            self.hunk.lines.truncate(kept);
        }
        if !self.has_ranges {
            if self.hunk.lines.is_empty() {
                return None;
            }
            let count = |side: fn(&DiffLine) -> Option<usize>| {
                self.hunk.lines.iter().filter_map(side).count()
            };
            let (old_count, new_count) = (count(DiffLine::old_line), count(DiffLine::new_line));
            self.hunk.old_count = old_count;
            self.hunk.new_count = new_count;
        }
        Some(self.hunk)
    }
}

/// Returns `true` when `line` and the first of the `following` lines are the `--- ` /
/// `+++ ` header of a file rather than a removed `-- ...` and an added `++ ...` line of
/// the open hunk `current`.
fn is_file_header_pair(line: &str, following: &[&str], current: Option<&OpenHunk>) -> bool {
    let Some(old_label) = line.strip_prefix("--- ") else {
        return false;
    };
    let Some(new_label) = following.first().and_then(|l| l.strip_prefix("+++ ")) else {
        return false;
    };
    let Some(hunk) = current else {
        return true;
    };
    if hunk.is_complete() || labels_name_one_file(old_label, new_label) {
        return true;
    }
    // Counts are unmet and the labels are inconclusive (a rename, or changed comments).
    // A file header is followed by a hunk. So is a change that ends its hunk, but then the
    // pair supplies exactly the lines that were still missing.
    let pair_completes_hunk = hunk.old_remaining == 1 && hunk.new_remaining == 1;
    let before_hunk = following
        .get(1)
        .is_some_and(|l| parse_hunk_header(l).is_some() || is_rangeless_hunk_header(l));
    before_hunk && !pair_completes_hunk
}

/// Returns `true` when `---`/`+++` labels are unmistakably file names: git's `a/` and
/// `b/` prefixes, `/dev/null` on one side, or the same name on both sides.
fn labels_name_one_file(old_label: &str, new_label: &str) -> bool {
    // `diff -u` appends a tab and a timestamp to the name.
    let [old_name, new_name] =
        [old_label, new_label].map(|label| label.split('\t').next().unwrap_or("").trim());
    (old_name.starts_with("a/") && new_name.starts_with("b/"))
        || old_name == "/dev/null"
        || new_name == "/dev/null"
        || old_name == new_name
}

/// Returns `true` for the text after `*** ` in the section markers of OpenAI's
/// apply_patch format.
fn is_apply_patch_marker(marker: &str) -> bool {
    [
        "Begin Patch",
        "End Patch",
        "End of File",
        "Add File: ",
        "Update File: ",
        "Delete File: ",
        "Move to: ",
    ]
    .iter()
    .any(|known| marker.starts_with(known))
}

/// Aligns a sequence of [`DiffLine`]s into side-by-side rows with 1-based line numbers.
///
/// Contiguous blocks of [`DiffLine::Removed`] followed by [`DiffLine::Added`] are zipped
/// horizontally so line replacements appear across from one another.
#[must_use]
pub fn build_side_by_side(lines: &[DiffLine]) -> Vec<SideBySideRow> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut removed_buf: Vec<SideCell> = Vec::new();
    let mut added_buf: Vec<SideCell> = Vec::new();

    let flush_pending =
        |removed: &mut Vec<SideCell>, added: &mut Vec<SideCell>, out: &mut Vec<SideBySideRow>| {
            let count = removed.len().max(added.len());
            let mut rem_iter = removed.drain(..);
            let mut add_iter = added.drain(..);
            for _ in 0..count {
                out.push(SideBySideRow {
                    left: rem_iter.next(),
                    right: add_iter.next(),
                });
            }
        };

    for line in lines {
        match line {
            DiffLine::Equal {
                old_line,
                new_line,
                content,
            } => {
                flush_pending(&mut removed_buf, &mut added_buf, &mut rows);
                rows.push(SideBySideRow {
                    left: Some(SideCell {
                        line_number: *old_line,
                        kind: SideCellKind::Equal,
                        content: content.clone(),
                    }),
                    right: Some(SideCell {
                        line_number: *new_line,
                        kind: SideCellKind::Equal,
                        content: content.clone(),
                    }),
                });
            }
            DiffLine::Removed { old_line, content } => {
                if !added_buf.is_empty() {
                    flush_pending(&mut removed_buf, &mut added_buf, &mut rows);
                }
                removed_buf.push(SideCell {
                    line_number: *old_line,
                    kind: SideCellKind::Removed,
                    content: content.clone(),
                });
            }
            DiffLine::Added { new_line, content } => {
                added_buf.push(SideCell {
                    line_number: *new_line,
                    kind: SideCellKind::Added,
                    content: content.clone(),
                });
            }
        }
    }

    flush_pending(&mut removed_buf, &mut added_buf, &mut rows);
    rows
}

/// Converts collapsed [`DiffHunk`]s into aligned [`SideBySideHunk`]s.
#[must_use]
pub fn build_side_by_side_hunks(hunks: &[DiffHunk]) -> Vec<SideBySideHunk> {
    hunks
        .iter()
        .map(|hunk| SideBySideHunk {
            old_start: hunk.old_start,
            old_count: hunk.old_count,
            new_start: hunk.new_start,
            new_count: hunk.new_count,
            rows: build_side_by_side(&hunk.lines),
        })
        .collect()
}

/// Classifies a fenced Markdown block into [`ArtifactKind`] using its optional fence
/// info string (e.g. `"mermaid"`, `"html:index.html"`, `"svg"`, `"diff"`) and content heuristics.
#[must_use]
pub fn detect_artifact_kind(fence_info: Option<&str>, content: &str) -> ArtifactKind {
    let (lang, filename) = parse_fence_info(fence_info);

    if let Some(ref lang_tag) = lang {
        match lang_tag.as_str() {
            "svg" | "image/svg+xml" => return ArtifactKind::Svg,
            "html" | "htm" | "xhtml" => return ArtifactKind::Html,
            "mermaid" | "mmd" => return ArtifactKind::Mermaid,
            "diff" | "patch" | "udiff" => return ArtifactKind::Diff,
            "xml" if looks_like_svg(content) => return ArtifactKind::Svg,
            _ => {}
        }
    }

    if let Some(ref file) = filename
        && let Some(ext) = file.rsplit('.').next()
        && file.contains('.')
    {
        match ext.to_ascii_lowercase().as_str() {
            "svg" => return ArtifactKind::Svg,
            "html" | "htm" => return ArtifactKind::Html,
            "mmd" | "mermaid" => return ArtifactKind::Mermaid,
            "diff" | "patch" => return ArtifactKind::Diff,
            _ => {}
        }
    }

    let is_generic_or_missing = matches!(
        lang.as_deref(),
        None | Some("" | "text" | "txt" | "plain" | "plaintext" | "markup" | "diagram")
    );
    if is_generic_or_missing {
        if looks_like_svg(content) {
            return ArtifactKind::Svg;
        }
        if looks_like_html(content) {
            return ArtifactKind::Html;
        }
        if looks_like_mermaid(content) {
            return ArtifactKind::Mermaid;
        }
        if looks_like_unified_diff(content) {
            return ArtifactKind::Diff;
        }
    }

    ArtifactKind::Code
}

/// Extracts all fenced code/artifact blocks from `markdown` using `shale-core`'s
/// incremental Markdown block splitter and classifies each block with [`detect_artifact_kind`].
#[must_use]
pub fn extract_fenced_artifacts(markdown: &str) -> Vec<DetectedArtifact> {
    let blocks = split_markdown_blocks(markdown);
    let mut artifacts = Vec::new();

    for block in blocks {
        if let MarkdownBlockKind::CodeFence {
            ref language,
            closed,
            ..
        } = block.kind
        {
            let raw = block.as_str(markdown);
            let (raw_info, body) = split_fenced_block_body(raw, closed);
            let effective_info = raw_info.or(language.as_deref());
            let (norm_lang, filename) = parse_fence_info(effective_info);
            let kind = detect_artifact_kind(effective_info, body);
            let line_count = if body.is_empty() {
                0
            } else {
                split_diff_lines(body).len()
            };

            artifacts.push(DetectedArtifact {
                kind,
                language: norm_lang,
                filename,
                content: body.to_owned(),
                line_count,
                closed,
                start: block.start,
                end: block.end,
            });
        }
    }

    artifacts
}

fn split_fenced_block_body(raw_block: &str, closed: bool) -> (Option<&str>, &str) {
    let Some(first_nl) = raw_block.find('\n') else {
        // Opening fence line with no newline yet (early streaming token).
        let info = strip_opening_fence_prefix(raw_block);
        return (info, "");
    };

    let open_line = raw_block
        .get(..first_nl)
        .unwrap_or("")
        .strip_suffix('\r')
        .unwrap_or(raw_block.get(..first_nl).unwrap_or(""));
    let info = strip_opening_fence_prefix(open_line);

    let after_open = raw_block.get(first_nl + 1..).unwrap_or("");
    if !closed {
        return (info, after_open);
    }

    // Strip the final closing fence line (ignoring an optional trailing newline).
    let trimmed_end = after_open
        .strip_suffix('\n')
        .unwrap_or(after_open)
        .strip_suffix('\r')
        .unwrap_or(after_open.strip_suffix('\n').unwrap_or(after_open));

    let body = match trimmed_end.rfind('\n') {
        Some(prev_nl) => trimmed_end.get(..prev_nl).unwrap_or(""),
        None => "",
    };
    let body = body.strip_suffix('\r').unwrap_or(body);
    (info, body)
}

fn strip_opening_fence_prefix(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let first_byte = *trimmed.as_bytes().first()?;
    if first_byte != b'`' && first_byte != b'~' {
        return None;
    }
    let fence_len = trimmed.bytes().take_while(|&b| b == first_byte).count();
    let rest = trimmed.get(fence_len..)?.trim();
    if rest.is_empty() { None } else { Some(rest) }
}

fn parse_fence_info(info: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = info.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };

    // Handle `lang:path/to/file.rs` or `lang title="path/to/file.rs"`.
    let first_token = raw.split_whitespace().next().unwrap_or(raw);
    if let Some((lang_part, file_part)) = first_token.split_once(':') {
        let lang = lang_part.trim().to_ascii_lowercase();
        let file = file_part.trim();
        return (
            (!lang.is_empty()).then_some(lang),
            (!file.is_empty()).then_some(file.to_owned()),
        );
    }

    let lang = first_token.to_ascii_lowercase();
    let filename = raw
        .get(first_token.len()..)
        .map(str::trim)
        .and_then(|rest| {
            if rest.is_empty() {
                return None;
            }
            for key in ["title=", "file=", "filename=", "path="] {
                if let Some(val) = rest.strip_prefix(key) {
                    let clean = val.trim().trim_matches('"').trim_matches('\'');
                    if !clean.is_empty() {
                        return Some(clean.to_owned());
                    }
                }
            }
            None
        });

    ((!lang.is_empty()).then_some(lang), filename)
}

fn looks_like_svg(content: &str) -> bool {
    let trimmed = content.trim_start();
    let lower_prefix: String = trimmed
        .chars()
        .take(128)
        .collect::<String>()
        .to_ascii_lowercase();
    lower_prefix.starts_with("<svg")
        || (lower_prefix.starts_with("<?xml") && lower_prefix.contains("<svg"))
}

fn looks_like_html(content: &str) -> bool {
    let trimmed = content.trim_start();
    let lower_prefix: String = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    lower_prefix.starts_with("<!doctype html")
        || lower_prefix.starts_with("<html")
        || (lower_prefix.starts_with("<div") && content.contains("</div>"))
}

fn looks_like_mermaid(content: &str) -> bool {
    let first_non_empty = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("%%"));
    let Some(first) = first_non_empty else {
        return false;
    };

    const MERMAID_PREFIXES: &[&str] = &[
        "flowchart ",
        "flowchart\t",
        "graph ",
        "graph\t",
        "sequenceDiagram",
        "classDiagram",
        "stateDiagram",
        "erDiagram",
        "journey",
        "gantt",
        "pie",
        "mindmap",
        "timeline",
        "gitGraph",
        "xychart-beta",
        "quadrantChart",
        "requirementDiagram",
        "C4Context",
    ];
    MERMAID_PREFIXES.iter().any(|p| first.starts_with(p))
}

fn looks_like_unified_diff(content: &str) -> bool {
    let mut saw_minus_header = false;
    let mut saw_plus_header = false;
    for raw in content.lines().take(64) {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if parse_hunk_header(line).is_some() {
            return true;
        }
        if line.starts_with("--- ") {
            saw_minus_header = true;
        } else if saw_minus_header && line.starts_with("+++ ") {
            saw_plus_header = true;
        }
    }
    saw_minus_header && saw_plus_header
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end_idx = rest.find(" @@")?;
    let body = rest.get(..end_idx)?;
    let (old_part, new_part) = body.split_once(" +")?;
    let (old_start, old_count) = parse_range_spec(old_part)?;
    let (new_start, new_count) = parse_range_spec(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

/// Returns `true` for hunk headers without line ranges, such as `@@` or `@@ def f(): @@`.
///
/// `@@ -` introduces ranges, so a header that starts that way and does not parse is
/// malformed rather than rangeless.
fn is_rangeless_hunk_header(line: &str) -> bool {
    line.strip_prefix("@@").is_some_and(|rest| {
        rest.trim().is_empty() || (rest.starts_with(' ') && !rest.starts_with(" -"))
    })
}

fn parse_range_spec(spec: &str) -> Option<(usize, usize)> {
    match spec.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((spec.parse().ok()?, 1)),
    }
}

fn build_hunk_from_slice(slice: &[DiffLine], all_lines: &[DiffLine], start_idx: usize) -> DiffHunk {
    let old_count = slice.iter().filter(|l| l.old_line().is_some()).count();
    let new_count = slice.iter().filter(|l| l.new_line().is_some()).count();

    let old_start = slice
        .iter()
        .find_map(DiffLine::old_line)
        .unwrap_or_else(|| {
            // Pure insertion hunk: report the preceding old line number (or 0 at start of file).
            all_lines
                .get(..start_idx)
                .and_then(|prefix| prefix.iter().rev().find_map(DiffLine::old_line))
                .unwrap_or(0)
        });

    let new_start = slice
        .iter()
        .find_map(DiffLine::new_line)
        .unwrap_or_else(|| {
            // Pure deletion hunk: report the preceding new line number (or 0 at start of file).
            all_lines
                .get(..start_idx)
                .and_then(|prefix| prefix.iter().rev().find_map(DiffLine::new_line))
                .unwrap_or(0)
        });

    DiffHunk {
        old_start,
        old_count,
        new_start,
        new_count,
        lines: slice.to_vec(),
    }
}

fn split_diff_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum RawOp {
    Equal(usize),
    Removed(usize),
    Added(usize),
}

enum WorkItem {
    Diff {
        a_start: usize,
        a_end: usize,
        b_start: usize,
        b_end: usize,
    },
    EmitEqual {
        a_start: usize,
        len: usize,
    },
}

/// Iterative linear-space Myers divide-and-conquer diff over line slices.
///
/// Returns `true` if a linear fallback was triggered due to exceeding safety bounds.
fn myers_diff_slices(a: &[&str], b: &[&str], out: &mut Vec<RawOp>) -> bool {
    let mut used_fallback = false;
    let mut vf: Vec<isize> = Vec::new();
    let mut vb: Vec<isize> = Vec::new();

    // Explicit LIFO stack processed in order so output ops are emitted left-to-right.
    let mut stack = vec![WorkItem::Diff {
        a_start: 0,
        a_end: a.len(),
        b_start: 0,
        b_end: b.len(),
    }];

    while let Some(item) = stack.pop() {
        match item {
            WorkItem::EmitEqual { a_start, len } => {
                for offset in 0..len {
                    out.push(RawOp::Equal(a_start + offset));
                }
            }
            WorkItem::Diff {
                mut a_start,
                mut a_end,
                mut b_start,
                mut b_end,
            } => {
                // Trim common prefix.
                let mut prefix_len = 0usize;
                while a_start + prefix_len < a_end
                    && b_start + prefix_len < b_end
                    && a.get(a_start + prefix_len) == b.get(b_start + prefix_len)
                {
                    out.push(RawOp::Equal(a_start + prefix_len));
                    prefix_len += 1;
                }
                a_start += prefix_len;
                b_start += prefix_len;

                // Trim common suffix (deferred onto stack so it emits after the middle).
                let mut suffix_len = 0usize;
                while a_end > a_start && b_end > b_start && a.get(a_end - 1) == b.get(b_end - 1) {
                    a_end -= 1;
                    b_end -= 1;
                    suffix_len += 1;
                }
                if suffix_len > 0 {
                    stack.push(WorkItem::EmitEqual {
                        a_start: a_end,
                        len: suffix_len,
                    });
                }

                let n = a_end.saturating_sub(a_start);
                let m = b_end.saturating_sub(b_start);
                if n == 0 {
                    for idx in b_start..b_end {
                        out.push(RawOp::Added(idx));
                    }
                    continue;
                }
                if m == 0 {
                    for idx in a_start..a_end {
                        out.push(RawOp::Removed(idx));
                    }
                    continue;
                }

                if n.saturating_add(m) > MAX_MYERS_COMBINED_LINES {
                    used_fallback = true;
                    emit_linear_fallback(a_start..a_end, b_start..b_end, out);
                    continue;
                }

                let (Some(a_sub), Some(b_sub)) = (a.get(a_start..a_end), b.get(b_start..b_end))
                else {
                    used_fallback = true;
                    emit_linear_fallback(a_start..a_end, b_start..b_end, out);
                    continue;
                };

                let Some(snake) = find_middle_snake(a_sub, b_sub, &mut vf, &mut vb) else {
                    used_fallback = true;
                    emit_linear_fallback(a_start..a_end, b_start..b_end, out);
                    continue;
                };

                let left_size = snake.x_start.saturating_add(snake.y_start);
                let right_size = n
                    .saturating_sub(snake.x_end)
                    .saturating_add(m.saturating_sub(snake.y_end));
                let snake_len = snake.x_end.saturating_sub(snake.x_start);

                // Defensive progress guard: both child subproblems must be strictly smaller.
                if left_size >= n.saturating_add(m) || right_size >= n.saturating_add(m) {
                    used_fallback = true;
                    emit_linear_fallback(a_start..a_end, b_start..b_end, out);
                    continue;
                }

                // Push in reverse execution order: right, then middle snake, then left.
                if right_size > 0 {
                    stack.push(WorkItem::Diff {
                        a_start: a_start + snake.x_end,
                        a_end,
                        b_start: b_start + snake.y_end,
                        b_end,
                    });
                }
                if snake_len > 0 {
                    stack.push(WorkItem::EmitEqual {
                        a_start: a_start + snake.x_start,
                        len: snake_len,
                    });
                }
                if left_size > 0 {
                    stack.push(WorkItem::Diff {
                        a_start,
                        a_end: a_start + snake.x_start,
                        b_start,
                        b_end: b_start + snake.y_start,
                    });
                }
            }
        }
    }

    used_fallback
}

fn emit_linear_fallback(a_range: Range<usize>, b_range: Range<usize>, out: &mut Vec<RawOp>) {
    for idx in a_range {
        out.push(RawOp::Removed(idx));
    }
    for idx in b_range {
        out.push(RawOp::Added(idx));
    }
}

#[derive(Debug, Clone, Copy)]
struct MiddleSnake {
    x_start: usize,
    y_start: usize,
    x_end: usize,
    y_end: usize,
}

/// Finds the middle snake of an optimal edit path between non-empty slices `a` and `b`
/// using Myers' bidirectional O(ND) search in O(N + M) space.
fn find_middle_snake(
    a: &[&str],
    b: &[&str],
    vf: &mut Vec<isize>,
    vb: &mut Vec<isize>,
) -> Option<MiddleSnake> {
    let n = a.len();
    let m = b.len();
    let max_d = n.saturating_add(m).div_ceil(2);
    let d_limit = max_d.min(MAX_MYERS_HALF_DISTANCE);

    let n_isize = isize::try_from(n).ok()?;
    let m_isize = isize::try_from(m).ok()?;
    let delta = n_isize - m_isize;
    let delta_is_odd = (delta & 1) != 0;

    let buf_len = d_limit.saturating_mul(2).saturating_add(3);
    let offset = isize::try_from(d_limit).ok()? + 1;
    vf.clear();
    vf.resize(buf_len, -1);
    vb.clear();
    vb.resize(buf_len, -1);

    let max_d_isize = isize::try_from(d_limit).ok()?;
    for d in 0..=max_d_isize {
        // Forward pass along diagonals k = x - y.
        let mut k = -d;
        while k <= d {
            let k_idx = usize::try_from(k + offset).ok()?;
            let start_x = if d == 0 {
                Some(0isize)
            } else {
                let down = (k != d && vf[k_idx + 1] >= 0)
                    .then_some(vf[k_idx + 1])
                    .filter(|&cand_x| {
                        let cand_y = cand_x - k;
                        cand_x <= n_isize && cand_y >= 0 && cand_y <= m_isize
                    });
                let right = (k != -d && vf[k_idx - 1] >= 0)
                    .then_some(vf[k_idx - 1] + 1)
                    .filter(|&cand_x| {
                        let cand_y = cand_x - k;
                        cand_x <= n_isize && cand_y >= 0 && cand_y <= m_isize
                    });
                match (down, right) {
                    (Some(xd), Some(xr)) => Some(xd.max(xr)),
                    (Some(xd), None) => Some(xd),
                    (None, Some(xr)) => Some(xr),
                    (None, None) => None,
                }
            };

            let Some(x0_isize) = start_x else {
                vf[k_idx] = -1;
                k += 2;
                continue;
            };
            let x_start = usize::try_from(x0_isize).ok()?;
            let y_start = usize::try_from(x0_isize - k).ok()?;
            let mut x = x_start;
            let mut y = y_start;

            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            vf[k_idx] = isize::try_from(x).ok()?;

            if delta_is_odd && d > 0 {
                let c = delta - k;
                if c > -d && c < d {
                    let c_idx = usize::try_from(c + offset).ok()?;
                    let bx = vb[c_idx];
                    if bx >= 0 && isize::try_from(x).ok()? + bx >= n_isize {
                        return Some(MiddleSnake {
                            x_start,
                            y_start,
                            x_end: x,
                            y_end: y,
                        });
                    }
                }
            }
            k += 2;
        }

        // Backward pass along diagonals c = (n - x) - (m - y) = delta - k.
        let mut c = -d;
        while c <= d {
            let c_idx = usize::try_from(c + offset).ok()?;
            let start_bx = if d == 0 {
                Some(0isize)
            } else {
                let down = (c != d && vb[c_idx + 1] >= 0)
                    .then_some(vb[c_idx + 1])
                    .filter(|&cand_bx| {
                        let cand_by = cand_bx - c;
                        cand_bx <= n_isize && cand_by >= 0 && cand_by <= m_isize
                    });
                let right = (c != -d && vb[c_idx - 1] >= 0)
                    .then_some(vb[c_idx - 1] + 1)
                    .filter(|&cand_bx| {
                        let cand_by = cand_bx - c;
                        cand_bx <= n_isize && cand_by >= 0 && cand_by <= m_isize
                    });
                match (down, right) {
                    (Some(bd), Some(br)) => Some(bd.max(br)),
                    (Some(bd), None) => Some(bd),
                    (None, Some(br)) => Some(br),
                    (None, None) => None,
                }
            };

            let Some(bx0_isize) = start_bx else {
                vb[c_idx] = -1;
                c += 2;
                continue;
            };
            let bx_start = usize::try_from(bx0_isize).ok()?;
            let by_start = usize::try_from(bx0_isize - c).ok()?;
            let mut bx = bx_start;
            let mut by = by_start;

            while bx < n && by < m && a[n - 1 - bx] == b[m - 1 - by] {
                bx += 1;
                by += 1;
            }
            vb[c_idx] = isize::try_from(bx).ok()?;

            if !delta_is_odd {
                let k_fwd = delta - c;
                if k_fwd >= -d && k_fwd <= d {
                    let k_idx = usize::try_from(k_fwd + offset).ok()?;
                    let fx = vf[k_idx];
                    if fx >= 0 && fx + isize::try_from(bx).ok()? >= n_isize {
                        return Some(MiddleSnake {
                            x_start: n - bx,
                            y_start: m - by,
                            x_end: n - bx_start,
                            y_end: m - by_start,
                        });
                    }
                }
            }
            c += 2;
        }
    }

    None
}
