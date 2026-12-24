//! Pure-Rust artifact extractor, multi-turn revision grouping, and diff helpers.
//!
//! Built on top of [`crate::diff`] and [`crate::markdown`], this module extracts
//! reviewable artifacts (named code fences, substantial code blocks, unified diffs,
//! HTML/SVG/Mermaid diagrams, structured configs, and Markdown documents) along an
//! active [`ConversationTree`] branch and groups successive revisions into
//! [`ArtifactHistory`] (`v1`, `v2`, …).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};

use serde::{Deserialize, Serialize};

use crate::diff::{
    ArtifactKind, DetectedArtifact, DiffHunk, LineDiff, SideBySideHunk, build_side_by_side_hunks,
    collapse_hunks, compute_line_diff, detect_artifact_kind, extract_reply_artifacts,
    parse_unified_diff,
};
use crate::filename::{is_portable_filename_char, portable_file_name, trim_file_name};
use crate::ids::MessageId;
use crate::tree::{ConversationTree, Message, MessageStatus};

/// Minimum line count for an unnamed plain-code fence to be auto-extracted into
/// the branch artifact list.
pub const MIN_SUBSTANTIAL_CODE_LINES: usize = 12;

/// Minimum line count for an unnamed structured config fence (`json`, `toml`, `yaml`)
/// or Markdown fence to be auto-extracted into the branch artifact list.
pub const MIN_STRUCTURED_BLOCK_LINES: usize = 6;

/// Extensions a saved artifact may keep, in lowercase: text that desktop systems open in an
/// editor or viewer, not run. Any other extension gets `.txt` appended, because the list of
/// extensions that some system runs or resolves (`.bat`, `.hta`, `.url`, `.desktop`,
/// `.command`, and many more) is open-ended.
const PASSIVE_EXTENSIONS: &[&str] = &[
    "adoc",
    "astro",
    "bib",
    "c",
    "cc",
    "cfg",
    "clj",
    "cmake",
    "conf",
    "cpp",
    "cs",
    "css",
    "csv",
    "cxx",
    "dart",
    "diff",
    "ex",
    "exs",
    "example",
    "fs",
    "glsl",
    "go",
    "gql",
    "gradle",
    "graphql",
    "h",
    "hcl",
    "hh",
    "hpp",
    "hrl",
    "hs",
    "hxx",
    "ini",
    "ipynb",
    "java",
    "json",
    "json5",
    "jsonc",
    "jsonl",
    "jsx",
    "kt",
    "kts",
    "less",
    "lock",
    "log",
    "m",
    "markdown",
    "md",
    "mdx",
    "mermaid",
    "metal",
    "ml",
    "mli",
    "mm",
    "mmd",
    "nim",
    "nix",
    "patch",
    "properties",
    "proto",
    "r",
    "rs",
    "rst",
    "sass",
    "scala",
    "scss",
    "sol",
    "sql",
    "sv",
    "svelte",
    "swift",
    "tex",
    "tf",
    "tfvars",
    "toml",
    "ts",
    "tsv",
    "tsx",
    "txt",
    "typ",
    "v",
    "vert",
    "vhd",
    "vue",
    "wgsl",
    "xml",
    "yaml",
    "yml",
    "zig",
];

/// Extensions of common source and web formats that some systems do run or render on a
/// double-click (`.js` and `.py` on Windows, for example). Saving such code is ordinary use, so
/// they are kept, except in a name such as `Invoice.pdf.js`: see [`SOURCE_NAME_PARTS`].
const ACTIVE_SOURCE_EXTENSIONS: &[&str] = &[
    "bash", "cjs", "fish", "htm", "html", "js", "lua", "mjs", "php", "pl", "py", "rb", "sh", "svg",
    "zsh",
];

/// What may stand between the name and an active extension, besides numbers: `app.test.js`.
/// Anything else could pose as the real extension where the system hides the last one, as
/// Windows does by default, and a list of extensions to refuse would never be complete.
const SOURCE_NAME_PARTS: &[&str] = &[
    "bundle", "client", "config", "dev", "e2e", "esm", "global", "min", "mock", "module", "prod",
    "server", "setup", "spec", "stories", "test", "umd", "worker",
];

/// Default number of unchanged context lines around each collapsed diff hunk.
pub const DEFAULT_DIFF_CONTEXT_LINES: usize = 3;

/// Share of lines, in percent, that an unnamed block must have in common with the latest
/// revision of an unnamed artifact to become its next revision.
///
/// Boilerplate such as imports is normally a smaller share of a block. A block that falls
/// short starts a new artifact, because a missing link between two versions is easier to
/// live with than a diff between unrelated programs. A block that only grew or shrank is a
/// revision too, although its share of common lines can be small.
pub const MIN_REVISION_SIMILARITY_PERCENT: usize = 70;

/// Share of the lines of the shorter block, in percent, that the longer one must contain for
/// the two to be revisions of each other at any length.
const MIN_CONTAINED_LINES_PERCENT: usize = 90;

/// Shortest block that can be recognized as a part of a longer one.
const MIN_CONTAINED_LINES: usize = 8;

/// Fewest common lines or words that count as similarity, unless the two texts are equal.
const MIN_COMMON_REVISION_PARTS: usize = 3;

/// Blocks with fewer lines are compared by words. One edited line is a large share of a small
/// diagram, and all of an SVG that is written on one line.
const MIN_LINES_TO_COMPARE_LINES: usize = 6;

/// Unnamed artifacts of the same language that a block is compared with, newest first. The
/// artifact list is rebuilt while the pane renders, so the work per block must be bounded.
const MAX_REVISION_CANDIDATES: usize = 16;

/// Minimum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MIN_WIDTH: f32 = 360.0;

/// Maximum resizable width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_MAX_WIDTH: f32 = 680.0;

/// Default width of the right-hand Artifact / Diff Side Pane in logical pixels.
pub const ARTIFACT_PANE_DEFAULT_WIDTH: f32 = 460.0;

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

/// Extracts all reviewable artifacts along the active branch of `tree` and groups
/// multi-turn revisions into [`ArtifactHistory`] entries.
///
/// Switching branches via [`ConversationTree::switch_sibling`] automatically isolates
/// sibling branches because only [`ConversationTree::active_path`] is inspected.
#[must_use]
pub fn extract_tree_artifacts(tree: &ConversationTree) -> Vec<ArtifactHistory> {
    let active = tree.current_active_path();
    extract_branch_artifacts(&active)
}

/// Tells whether a branch that is not shown holds a version of `history`, for example the reply
/// that a regenerated one replaced. Such versions are never part of `history` itself.
///
/// This reads the messages of all other branches, so callers that render should cache it.
#[must_use]
pub fn has_versions_on_other_branches(tree: &ConversationTree, history: &ArtifactHistory) -> bool {
    let shown: HashSet<MessageId> = tree
        .current_active_path()
        .iter()
        .map(|msg| msg.id)
        .collect();
    if shown.len() == tree.len() {
        return false;
    }
    let file_key = artifact_file_key(history.filename.as_deref());
    let versions: Vec<LineFingerprint> = if file_key.is_some() {
        Vec::new()
    } else {
        history
            .revisions
            .iter()
            .rev()
            .take(MAX_REVISION_CANDIDATES)
            .map(|revision| LineFingerprint::new(&revision.content))
            .collect()
    };
    let bucket = unnamed_bucket(history.language.as_deref(), history.kind);
    tree.all_messages()
        .filter(|msg| !shown.contains(&msg.id) && !msg.status.is_in_progress())
        .flat_map(|msg| {
            extract_reply_artifacts(&msg.content, msg.status == MessageStatus::Complete)
        })
        .filter(is_extractable_artifact)
        .any(|block| {
            let block_key = artifact_file_key(block.filename.as_deref());
            if file_key.is_some() || block_key.is_some() {
                return file_key == block_key;
            }
            if unnamed_bucket(block.language.as_deref(), block.kind) != bucket {
                return false;
            }
            let lines = LineFingerprint::new(&block.content);
            versions
                .iter()
                .any(|version| version.revision_similarity(&lines).is_some())
        })
}

/// Extracts and groups artifacts across an ordered slice of active-branch messages.
///
/// Blocks with the same file name are revisions of one artifact. An unnamed block becomes a
/// revision only if its text is similar to the latest revision of an unnamed artifact of the
/// same language (see [`MIN_REVISION_SIMILARITY_PERCENT`]). Otherwise it starts an artifact.
#[must_use]
pub fn extract_branch_artifacts(messages: &[&Message]) -> Vec<ArtifactHistory> {
    let mut histories: Vec<ArtifactHistory> = Vec::new();
    let mut file_histories: HashMap<String, usize> = HashMap::new();
    let mut unnamed_histories: Vec<UnnamedHistory> = Vec::new();
    let mut unnamed_title_counts: HashMap<String, usize> = HashMap::new();

    for msg in messages {
        let blocks: Vec<(usize, DetectedArtifact)> =
            extract_reply_artifacts(&msg.content, msg.status == MessageStatus::Complete)
                .into_iter()
                .enumerate()
                .filter(|(_, block)| is_extractable_artifact(block))
                .collect();
        let unnamed: Vec<UnnamedBlock> = blocks
            .iter()
            .filter(|(_, block)| artifact_file_key(block.filename.as_deref()).is_none())
            .map(|(block_index, block)| UnnamedBlock {
                block_index: *block_index,
                bucket: unnamed_bucket(block.language.as_deref(), block.kind),
                lines: LineFingerprint::new(&block.content),
            })
            .collect();
        // The similarity of a block changes with every token. Comparing only finished replies
        // keeps an artifact from moving between histories while the user looks at it.
        let mut matches = if msg.status.is_in_progress() {
            HashMap::new()
        } else {
            match_unnamed_blocks(&unnamed, &unnamed_histories)
        };
        let mut unnamed = unnamed.into_iter();

        for (block_index, block) in blocks {
            let revision = new_revision(msg.id, block_index, block);
            if let Some(file_key) = artifact_file_key(revision.filename.as_deref()) {
                if let Some(&history_idx) = file_histories.get(&file_key) {
                    append_revision(&mut histories, history_idx, revision);
                } else {
                    file_histories.insert(file_key.clone(), histories.len());
                    histories.push(new_history(file_key, revision));
                }
                continue;
            }

            let Some(unnamed_block) = unnamed.next() else {
                continue;
            };
            if let Some(slot) = matches.remove(&block_index)
                && let Some(known) = unnamed_histories.get_mut(slot)
            {
                known.lines = unnamed_block.lines;
                append_revision(&mut histories, known.history_idx, revision);
                continue;
            }
            unnamed_histories.push(UnnamedHistory {
                history_idx: histories.len(),
                bucket: unnamed_block.bucket,
                lines: unnamed_block.lines,
            });
            let mut history = new_history(unnamed_artifact_id(msg.id, block_index), revision);
            // Two artifacts called "Python Snippet" could not be told apart in the pane.
            let count = unnamed_title_counts
                .entry(history.title.clone())
                .or_insert(0);
            *count += 1;
            if *count > 1 {
                history.title = format!("{} {count}", history.title);
            }
            histories.push(history);
        }
    }

    histories
}

fn new_revision(
    message_id: MessageId,
    block_index: usize,
    block: DetectedArtifact,
) -> ArtifactRevision {
    ArtifactRevision {
        version: 1,
        message_id,
        block_index,
        kind: block.kind,
        title: build_artifact_title(
            block.kind,
            block.language.as_deref(),
            block.filename.as_deref(),
        ),
        language: block.language,
        filename: block.filename,
        line_count: block.line_count,
        byte_len: block.content.len(),
        content: block.content,
        closed: block.closed,
        start: block.start,
        end: block.end,
    }
}

fn new_history(id: String, revision: ArtifactRevision) -> ArtifactHistory {
    ArtifactHistory {
        id,
        title: revision.title.clone(),
        kind: revision.kind,
        language: revision.language.clone(),
        filename: revision.filename.clone(),
        revisions: vec![revision],
    }
}

fn append_revision(
    histories: &mut [ArtifactHistory],
    history_idx: usize,
    mut revision: ArtifactRevision,
) {
    let Some(history) = histories.get_mut(history_idx) else {
        return;
    };
    revision.version = history.revisions.len().saturating_add(1);
    history.kind = revision.kind;
    if revision.language.is_some() {
        history.language = revision.language.clone();
    }
    if revision.filename.is_some() {
        history.filename = revision.filename.clone();
        history.title = revision.title.clone();
    }
    history.revisions.push(revision);
}

/// Unnamed artifact that later blocks can join.
struct UnnamedHistory {
    history_idx: usize,
    bucket: String,
    /// Lines of the latest revision.
    lines: LineFingerprint,
}

struct UnnamedBlock {
    block_index: usize,
    bucket: String,
    lines: LineFingerprint,
}

/// Assigns the unnamed blocks of one reply to earlier unnamed artifacts, most similar pair
/// first. Returns a map from block index to position in `histories`.
///
/// The position of a block in its reply plays no part, so a block that a reply inserts before
/// an edited one does not take its place. An artifact gets at most one block of a reply: two
/// similar blocks in one reply are two snippets, not two versions.
fn match_unnamed_blocks(
    blocks: &[UnnamedBlock],
    histories: &[UnnamedHistory],
) -> HashMap<usize, usize> {
    let mut pairs: Vec<(usize, usize, usize)> = Vec::new();
    for block in blocks {
        let candidates = histories
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, history)| history.bucket == block.bucket)
            .take(MAX_REVISION_CANDIDATES);
        for (slot, history) in candidates {
            if let Some(similarity) = history.lines.revision_similarity(&block.lines) {
                pairs.push((similarity, slot, block.block_index));
            }
        }
    }
    // Ties go to the newest artifact, then to the first block.
    pairs.sort_unstable_by_key(|&(similarity, slot, block_index)| {
        (
            std::cmp::Reverse(similarity),
            std::cmp::Reverse(slot),
            block_index,
        )
    });

    let mut matches: HashMap<usize, usize> = HashMap::new();
    let mut taken: HashSet<usize> = HashSet::new();
    for (_, slot, block_index) in pairs {
        if !matches.contains_key(&block_index) && taken.insert(slot) {
            matches.insert(block_index, slot);
        }
    }
    matches
}

/// Sorted hashes of the lines and words of a block, for a comparison in linear time.
///
/// Indentation and lines without a letter or digit (`}`, `---`) are left out, because they say
/// nothing about what a block contains.
struct LineFingerprint {
    text: u64,
    lines: Vec<u64>,
    words: Vec<u64>,
}

impl LineFingerprint {
    fn new(content: &str) -> Self {
        let mut lines: Vec<u64> = content
            .lines()
            .map(str::trim)
            .filter(|line| line.chars().any(char::is_alphanumeric))
            .map(hash_text)
            .collect();
        lines.sort_unstable();
        let mut words: Vec<u64> = without_svg_root_tag(content)
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(hash_text)
            .collect();
        words.sort_unstable();
        Self {
            text: hash_text(content.trim()),
            lines,
            words,
        }
    }

    /// Returns the share of common lines, or of common words for small blocks, in per mille if
    /// `other` is similar enough to be a revision of `self`.
    fn revision_similarity(&self, other: &Self) -> Option<usize> {
        if self.text == other.text {
            return Some(1000);
        }
        let shorter = self.lines.len().min(other.lines.len());
        let (left, right) = if shorter < MIN_LINES_TO_COMPARE_LINES {
            (&self.words, &other.words)
        } else {
            (&self.lines, &other.lines)
        };
        let common = count_common(left, right);
        let total = left.len() + right.len();
        let is_similar = common >= MIN_COMMON_REVISION_PARTS
            && 2 * common * 100 >= total * MIN_REVISION_SIMILARITY_PERCENT;
        let is_contained =
            shorter >= MIN_CONTAINED_LINES && common * 100 >= shorter * MIN_CONTAINED_LINES_PERCENT;
        (is_similar || is_contained).then(|| 2 * common * 1000 / total)
    }
}

/// Skips `<svg …>` at the start: its namespace and size are the same in unrelated pictures.
fn without_svg_root_tag(content: &str) -> &str {
    let content = content.trim_start();
    content
        .strip_prefix("<svg")
        .and_then(|rest| rest.split_once('>'))
        .map_or(content, |(_, rest)| rest)
}

/// Counts the values that two sorted lists have in common.
fn count_common(left: &[u64], right: &[u64]) -> usize {
    let (mut left, mut right) = (left.iter().peekable(), right.iter().peekable());
    let mut common = 0usize;
    while let (Some(a), Some(b)) = (left.peek(), right.peek()) {
        match a.cmp(b) {
            std::cmp::Ordering::Less => {
                left.next();
            }
            std::cmp::Ordering::Greater => {
                right.next();
            }
            std::cmp::Ordering::Equal => {
                common += 1;
                left.next();
                right.next();
            }
        }
    }
    common
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Extracts reviewable artifacts contained in a single [`Message`] (for rendering
/// compact clickable artifact pills on assistant messages).
#[must_use]
pub fn extract_message_artifacts(message: &Message) -> Vec<ArtifactRevision> {
    extract_reply_artifacts(&message.content, message.status == MessageStatus::Complete)
        .into_iter()
        .enumerate()
        .filter(|(_, block)| is_extractable_artifact(block))
        .map(|(block_index, block)| new_revision(message.id, block_index, block))
        .collect()
}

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

/// Derives a safe, path-traversal-free filename for saving an artifact to disk.
///
/// The model chooses `raw`, so extensions that are not known to be text or source code get
/// `.txt` appended. Script and web extensions such as `.js`, which some systems do run, are kept
/// only where no other extension comes before them. Applying this function to its own result
/// changes nothing.
///
/// The result is valid on every desktop OS: letters of every script are kept, Windows
/// device names such as `con.py` are renamed, and overlong names are shortened.
#[must_use]
pub fn sanitize_artifact_filename(raw: &str, language: Option<&str>, kind: ArtifactKind) -> String {
    // The name is already shortened when its extension is checked, because shortening can turn
    // `.pdfxxxx.js` into `.pdf.js`. An added `.txt` can make it too long again.
    portable_file_name(&neutralize_extension(&clean_artifact_filename(
        raw, language, kind,
    )))
}

/// Reduces `raw` to a file name without a path, with a default extension if it has none.
fn clean_artifact_filename(raw: &str, language: Option<&str>, kind: ArtifactKind) -> String {
    // Take only the basename after any '/' or '\' separator.
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();

    let mut clean = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_whitespace() {
            clean.push('-');
        } else if ch.is_ascii_alphanumeric()
            || matches!(ch, '.' | '-' | '_')
            || (!ch.is_ascii() && is_portable_filename_char(ch))
        {
            clean.push(ch);
        }
    }

    let trimmed = trim_file_name(&clean);
    if !trimmed.is_empty() && trimmed.contains('.') {
        return portable_file_name(trimmed);
    }

    let stem = if trimmed.is_empty() {
        "artifact"
    } else {
        trimmed
    };
    let ext = default_extension(language, kind);
    portable_file_name(&format!("{stem}.{ext}"))
}

/// Appends `.txt` to `name` unless its last extension is safe to keep.
fn neutralize_extension(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let mut parts = lower.split('.').skip(1).collect::<Vec<_>>();
    let extension = parts.pop().unwrap_or_default();
    let is_source_name = || {
        parts.iter().all(|part| {
            SOURCE_NAME_PARTS.contains(part) || part.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    if PASSIVE_EXTENSIONS.contains(&extension)
        || (ACTIVE_SOURCE_EXTENSIONS.contains(&extension) && is_source_name())
    {
        name.to_owned()
    } else {
        format!("{name}.txt")
    }
}

fn default_extension(language: Option<&str>, kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Html => return "html",
        ArtifactKind::Svg => return "svg",
        ArtifactKind::Mermaid => return "mmd",
        ArtifactKind::Diff => return "diff",
        ArtifactKind::Code => {}
    }
    match language.map(str::to_ascii_lowercase).as_deref() {
        Some("rs" | "rust") => "rs",
        Some("ts" | "typescript") => "ts",
        Some("tsx") => "tsx",
        Some("js" | "javascript") => "js",
        Some("jsx") => "jsx",
        Some("py" | "python") => "py",
        Some("go" | "golang") => "go",
        Some("json" | "jsonc") => "json",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        Some("md" | "markdown") => "md",
        Some("sql") => "sql",
        Some("sh" | "bash" | "zsh") => "sh",
        Some("css") => "css",
        Some("c") => "c",
        Some("cpp" | "cc" | "cxx" | "c++") => "cpp",
        Some("java") => "java",
        Some("rb" | "ruby") => "rb",
        Some("xml") => "xml",
        _ => "txt",
    }
}

/// Decides whether a fenced block qualifies as a reviewable branch artifact.
#[must_use]
fn is_extractable_artifact(block: &DetectedArtifact) -> bool {
    // Named code fences (e.g. ```rust:crates/foo.rs) are always artifacts.
    if block
        .filename
        .as_deref()
        .is_some_and(|f| !f.trim().is_empty())
    {
        return true;
    }

    // Rich preview blocks (Diff, HTML, SVG, Mermaid) are always artifacts as long
    // as they have at least one non-empty line (or are actively streaming).
    if block.kind.supports_rich_preview() && (!block.content.trim().is_empty() || !block.closed) {
        return true;
    }

    // Structured configs (JSON/TOML/YAML) and Markdown docs qualify at a lower line threshold.
    if is_structured_language(block.language.as_deref())
        && block.line_count >= MIN_STRUCTURED_BLOCK_LINES
    {
        return true;
    }

    // Substantial unnamed code blocks (>= 12 lines).
    block.line_count >= MIN_SUBSTANTIAL_CODE_LINES
}

fn is_structured_language(lang: Option<&str>) -> bool {
    matches!(
        lang,
        Some("json" | "jsonc" | "toml" | "yaml" | "yml" | "md" | "markdown")
    )
}

fn artifact_file_key(filename: Option<&str>) -> Option<String> {
    let normalized = normalize_filename(filename?);
    (!normalized.is_empty()).then(|| format!("file:{normalized}"))
}

/// Identifies an unnamed artifact by its first block. Unlike a running number, this does not
/// change when a reply is added or another block no longer counts as an artifact.
fn unnamed_artifact_id(message_id: MessageId, block_index: usize) -> String {
    format!("unnamed:{}:{block_index}", message_id.as_uuid())
}

/// Groups unnamed blocks that can be revisions of each other. Tags of one language, such as
/// `py` and `python`, share a bucket.
fn unnamed_bucket(language: Option<&str>, kind: ArtifactKind) -> String {
    let extension = default_extension(language, kind);
    match language {
        Some(lang) if extension == "txt" && !matches!(lang, "text" | "txt" | "plaintext") => {
            format!("lang:{lang}")
        }
        _ => format!("ext:{extension}"),
    }
}

fn normalize_filename(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let stripped = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    stripped.to_ascii_lowercase()
}

fn build_artifact_title(
    kind: ArtifactKind,
    language: Option<&str>,
    filename: Option<&str>,
) -> String {
    if let Some(file) = filename.map(str::trim).filter(|f| !f.is_empty()) {
        return file.to_owned();
    }
    match kind {
        ArtifactKind::Html => "HTML Document".to_owned(),
        ArtifactKind::Svg => "SVG Graphic".to_owned(),
        ArtifactKind::Mermaid => "Mermaid Diagram".to_owned(),
        ArtifactKind::Diff => "Unified Diff".to_owned(),
        ArtifactKind::Code => match language.filter(|l| !l.is_empty()) {
            Some("md" | "markdown") => "Markdown Document".to_owned(),
            Some("json" | "jsonc") => "JSON Config".to_owned(),
            Some("toml") => "TOML Config".to_owned(),
            Some("yaml" | "yml") => "YAML Config".to_owned(),
            Some(lang) => format!("{} Snippet", capitalize_lang(lang)),
            None => "Code Artifact".to_owned(),
        },
    }
}

fn capitalize_lang(lang: &str) -> String {
    match lang {
        "rs" | "rust" => "Rust".to_owned(),
        "ts" | "typescript" => "TypeScript".to_owned(),
        "tsx" => "TSX".to_owned(),
        "js" | "javascript" => "JavaScript".to_owned(),
        "jsx" => "JSX".to_owned(),
        "py" | "python" => "Python".to_owned(),
        "go" | "golang" => "Go".to_owned(),
        "sql" => "SQL".to_owned(),
        "sh" | "bash" | "zsh" => "Shell".to_owned(),
        "cpp" | "c++" => "C++".to_owned(),
        "css" => "CSS".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Code".to_owned(),
            }
        }
    }
}

fn parse_info_lang_and_file(info: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = info.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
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

fn count_artifact_lines(content: &str) -> usize {
    if content.is_empty() {
        0
    } else {
        content.split('\n').count()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::provider::ProviderKind;
    use crate::tree::Conversation;

    fn make_long_code(lines: usize, prefix: &str) -> String {
        (1..=lines)
            .map(|i| format!("let {prefix}_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn push_user(tree: &mut ConversationTree, parent: Option<MessageId>, text: &str) -> MessageId {
        let conv_id = tree.conversation().id;
        tree.insert_message(Message::user(conv_id, parent, text))
            .expect("insert user message")
    }

    fn push_assistant(
        tree: &mut ConversationTree,
        parent: Option<MessageId>,
        text: impl Into<String>,
    ) -> MessageId {
        let conv_id = tree.conversation().id;
        tree.insert_message(Message::assistant(
            conv_id,
            parent,
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            text,
            crate::tree::MessageStatus::Complete,
        ))
        .expect("insert assistant message")
    }

    #[test]
    fn extractor_detects_named_substantial_and_diff_while_ignoring_short_snippets() {
        let mut tree = ConversationTree::new(Conversation::new("Artifacts"));
        let u1 = push_user(&mut tree, None, "Generate code");
        let long_rust = make_long_code(14, "val");
        let body = format!(
            "Short inline snippet:\n```rust\nlet x = 1;\nlet y = 2;\n```\n\n\
             Named file:\n```rust:crates/foo.rs\npub fn hi() -> i32 {{ 42 }}\n```\n\n\
             Substantial unnamed block:\n```rust\n{long_rust}\n```\n\n\
             Unified diff:\n```diff\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n```\n"
        );
        push_assistant(&mut tree, Some(u1), body);

        let histories = extract_tree_artifacts(&tree);
        assert_eq!(
            histories.len(),
            3,
            "short 2-line unnamed snippet must be ignored"
        );
        assert_eq!(histories[0].filename.as_deref(), Some("crates/foo.rs"));
        assert_eq!(histories[0].kind, ArtifactKind::Code);
        assert_eq!(histories[1].filename, None);
        assert_eq!(histories[1].language.as_deref(), Some("rust"));
        assert_eq!(histories[1].revisions[0].line_count, 14);
        assert_eq!(histories[2].kind, ArtifactKind::Diff);
    }

    #[test]
    fn multi_turn_revision_grouping_and_branch_isolation() {
        let mut tree = ConversationTree::new(Conversation::new("Branching Artifacts"));
        let u1 = push_user(&mut tree, None, "Write v1");
        let a1 = push_assistant(
            &mut tree,
            Some(u1),
            "```rust:src/lib.rs\npub fn alpha() -> i32 { 1 }\n```",
        );

        let u2 = push_user(&mut tree, Some(a1), "Update to v2");
        let a2 = push_assistant(
            &mut tree,
            Some(u2),
            "```rust:src/lib.rs\npub fn alpha() -> i32 { 2 }\n```",
        );

        let u3 = push_user(&mut tree, Some(a2), "Update to v3");
        let a3 = push_assistant(
            &mut tree,
            Some(u3),
            "```rust:src/lib.rs\npub fn alpha() -> i32 { 3 }\n```",
        );

        let main_branch = extract_tree_artifacts(&tree);
        assert_eq!(main_branch.len(), 1);
        assert_eq!(main_branch[0].version_count(), 3);
        assert_eq!(main_branch[0].revisions[0].version, 1);
        assert_eq!(main_branch[0].revisions[1].version, 2);
        assert_eq!(main_branch[0].revisions[2].version, 3);

        // Diff v2 -> v3
        let hunks = main_branch[0].hunks_for_revision(2, 3);
        assert_eq!(hunks.len(), 1);
        let sbs = main_branch[0].side_by_side_hunks_for_revision(2, 3);
        assert_eq!(sbs.len(), 1);
        assert_eq!(sbs[0].rows.len(), 1);

        // Create a sibling branch under u2 with a completely different revision!
        let a2_alt = push_assistant(
            &mut tree,
            Some(u2),
            "```rust:src/lib.rs\npub fn alpha() -> i32 { 99 }\n```",
        );
        // Active path now ends at a2_alt (v1 from a1 + v2 from a2_alt)
        let alt_branch = extract_tree_artifacts(&tree);
        assert_eq!(alt_branch.len(), 1);
        assert_eq!(alt_branch[0].version_count(), 2);
        assert!(alt_branch[0].revisions[1].content.contains("99"));

        // Switch back to original sibling branch via switch_sibling
        let switched = tree.switch_sibling(a2_alt, -1).expect("switch sibling");
        assert_eq!(switched, a3);
        let restored_branch = extract_tree_artifacts(&tree);
        assert_eq!(restored_branch.len(), 1);
        assert_eq!(restored_branch[0].version_count(), 3);
        assert!(restored_branch[0].revisions[2].content.contains("3"));
    }

    const CSV_PARSER: &str = "import csv\nimport sys\n\ndef parse(path):\n    rows = []\n    with open(path) as handle:\n        reader = csv.reader(handle)\n        for row in reader:\n            rows.append(row)\n    return rows\n\nif __name__ == '__main__':\n    print(parse(sys.argv[1]))";
    const HTTP_ROUTE: &str = "import sys\nfrom flask import Flask, jsonify\n\napp = Flask(__name__)\n\n@app.route('/users')\ndef users():\n    found = query('users')\n    if not found:\n        return jsonify([]), 404\n    return jsonify(found)\n\nif __name__ == '__main__':\n    app.run(port=8080)";

    fn fence(info: &str, code: &str) -> String {
        format!("```{info}\n{code}\n```\n")
    }

    /// Builds a branch with one user turn before every reply.
    fn branch(replies: &[String]) -> ConversationTree {
        let mut tree = ConversationTree::new(Conversation::new("Unnamed"));
        let mut parent = None;
        for reply in replies {
            let user = push_user(&mut tree, parent, "Next");
            parent = Some(push_assistant(&mut tree, Some(user), reply.clone()));
        }
        tree
    }

    fn contents(history: &ArtifactHistory) -> Vec<&str> {
        history
            .revisions
            .iter()
            .map(|r| r.content.as_str())
            .collect()
    }

    #[test]
    fn language_aliases_share_one_history() {
        let edited = CSV_PARSER.replace("rows.append(row)", "rows.append(tuple(row))");
        for (first, second) in [("python", "py"), ("py", "python")] {
            let tree = branch(&[fence(first, CSV_PARSER), fence(second, &edited)]);
            let histories = extract_tree_artifacts(&tree);
            assert_eq!(histories.len(), 1);
            assert_eq!(contents(&histories[0]), [CSV_PARSER, edited.as_str()]);
            assert_eq!(histories[0].revisions[1].version, 2);
        }
        let config = "a: 1\nb: 2\nc: 3\nd: 4\ne: 5\nf: 6";
        let tree = branch(&[fence("yaml", config), fence("yml", config)]);
        assert_eq!(extract_tree_artifacts(&tree).len(), 1);
    }

    #[test]
    fn unrelated_blocks_of_one_language_are_separate_artifacts() {
        for lang in ["python", ""] {
            let tree = branch(&[fence(lang, CSV_PARSER), fence(lang, HTTP_ROUTE)]);
            let histories = extract_tree_artifacts(&tree);
            assert_eq!(histories.len(), 2);
            assert_eq!(contents(&histories[0]), [CSV_PARSER]);
            assert_eq!(contents(&histories[1]), [HTTP_ROUTE]);
            assert_ne!(histories[0].id, histories[1].id);
            assert_ne!(histories[0].title, histories[1].title);
            assert!(!histories[1].can_diff(0));
        }
    }

    #[test]
    fn a_block_inserted_before_an_edited_one_does_not_take_its_history() {
        let edited = CSV_PARSER.replace("rows = []", "rows = list()");
        let tree = branch(&[
            fence("python", CSV_PARSER),
            fence("python", HTTP_ROUTE) + &fence("python", &edited),
        ]);
        let histories = extract_tree_artifacts(&tree);
        assert_eq!(histories.len(), 2);
        assert_eq!(contents(&histories[0]), [CSV_PARSER, edited.as_str()]);
        assert_eq!(contents(&histories[1]), [HTTP_ROUTE]);
    }

    #[test]
    fn similar_blocks_in_one_reply_stay_apart_and_each_keeps_its_own_history() {
        let sync = make_long_code(20, "sync");
        let variant = sync.replace("sync_3 ", "other_3 ");
        let both = fence("rust", &sync) + &fence("rust", &variant);
        let swapped = fence("rust", &variant) + &fence("rust", &sync);
        let tree = branch(&[both, swapped]);
        let histories = extract_tree_artifacts(&tree);
        assert_eq!(histories.len(), 2);
        assert_eq!(contents(&histories[0]), [sync.as_str(), sync.as_str()]);
        assert_eq!(
            contents(&histories[1]),
            [variant.as_str(), variant.as_str()]
        );
    }

    #[test]
    fn similarity_limit_is_exact() {
        let old = make_long_code(20, "a");
        let with_kept = |kept: usize| {
            let kept: Vec<&str> = old.lines().take(kept).collect();
            format!(
                "{}\n{}",
                kept.join("\n"),
                make_long_code(20 - kept.len(), "b")
            )
        };
        for (kept, expected) in [(14, 1), (13, 2)] {
            let tree = branch(&[fence("rust", &old), fence("rust", &with_kept(kept))]);
            assert_eq!(extract_tree_artifacts(&tree).len(), expected, "{kept} kept");
        }
    }

    #[test]
    fn a_block_that_only_grew_or_shrank_is_a_revision() {
        let small = make_long_code(15, "a");
        let grown = format!("{small}\n{}", make_long_code(30, "b"));
        // 14 of 15 lines are above the limit of 90 percent, and 13 are below it.
        let edited = grown.replacen("a_3 ", "c_3 ", 1);
        let edited_twice = edited.replacen("a_5 ", "c_5 ", 1);
        for (first, second, expected) in [
            (&small, &grown, 1),
            (&grown, &small, 1),
            (&small, &edited, 1),
            (&small, &edited_twice, 2),
        ] {
            let tree = branch(&[fence("rust", first), fence("rust", second)]);
            assert_eq!(extract_tree_artifacts(&tree).len(), expected);
        }
    }

    #[test]
    fn small_diagrams_keep_their_versions_and_unrelated_ones_stay_apart() {
        let icon = |shape: &str| {
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\">{shape}</svg>"
            )
        };
        let circle = icon("<circle cx=\"5\" cy=\"5\" r=\"4\" fill=\"red\"/>");
        let cases = [
            (
                "mermaid",
                "graph TD\n  A-->B\n  B-->C".to_owned(),
                "graph TD\n  A-->B\n  B-->D".to_owned(),
                1,
            ),
            (
                "mermaid",
                "graph TD\n  A[Login]-->B[Home]\n  B-->C[Logout]".to_owned(),
                "graph TD\n  A[Cart]-->B[Pay]\n  B-->C[Ship]".to_owned(),
                2,
            ),
            ("svg", circle.clone(), circle.replace("red", "blue"), 1),
            ("svg", circle, icon("<path d=\"M12 5v14\"/>"), 2),
        ];
        for (lang, first, second, expected) in cases {
            let tree = branch(&[fence(lang, &first), fence(lang, &second)]);
            assert_eq!(
                extract_tree_artifacts(&tree).len(),
                expected,
                "{first} / {second}"
            );
        }
    }

    #[test]
    fn versions_on_other_branches_are_reported_but_not_mixed_in() {
        for (info, other, expected) in [
            ("python", CSV_PARSER, true),
            ("python", HTTP_ROUTE, false),
            ("python:a.py", HTTP_ROUTE, true),
        ] {
            let mut tree = branch(&[fence(info, other)]);
            let first = tree.conversation().active_leaf.expect("reply");
            let histories = extract_tree_artifacts(&tree);
            assert!(!has_versions_on_other_branches(&tree, &histories[0]));

            let user = tree.get(first).expect("reply").parent_id;
            push_assistant(&mut tree, user, fence(info, CSV_PARSER));
            let histories = extract_tree_artifacts(&tree);
            assert_eq!(histories.len(), 1);
            assert_eq!(contents(&histories[0]), [CSV_PARSER]);
            assert_eq!(
                has_versions_on_other_branches(&tree, &histories[0]),
                expected,
                "{info}"
            );
        }
    }

    #[test]
    fn a_streaming_block_joins_only_when_its_reply_ends_and_its_id_still_resolves() {
        let mut tree = branch(&[fence("python", CSV_PARSER)]);
        let parent = tree.conversation().active_leaf;
        let conv_id = tree.conversation().id;
        let user = push_user(&mut tree, parent, "Again");
        let reply = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(user),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                fence("py", CSV_PARSER),
                crate::tree::MessageStatus::Streaming,
            ))
            .expect("insert streaming reply");
        let streaming = extract_tree_artifacts(&tree);
        assert_eq!(streaming.len(), 2);

        tree.get_mut(reply).expect("reply").status = crate::tree::MessageStatus::Complete;
        let done = extract_tree_artifacts(&tree);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, streaming[0].id);
        assert_eq!(
            done[0].revision_index_for_unnamed_id(&streaming[1].id),
            Some(1)
        );
    }

    #[test]
    fn unified_diff_parser_handles_unicode_eof_marker_and_truncated_streams() {
        let patch = "\
--- a/greeting.txt
+++ b/greeting.txt
@@ -1,3 +1,3 @@
 こんにちは世界
-旧バージョン 🚀
+新バージョン ✨
\\ No newline at end of file
@@ -10,2 +10,3 @@
 context
+added line
@@ -99,invalid
+dangling truncated line";

        let hunks = parse_unified_diff(patch);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[1].old_start, 10);
        assert!(
            hunks[0]
                .lines
                .iter()
                .any(|l| l.content().contains("新バージョン"))
        );
    }

    #[test]
    fn line_diff_5000_lines_completes_quickly() {
        let old: String = (0..5_000)
            .map(|i| format!("line_{i}: shared_payload_value"))
            .collect::<Vec<_>>()
            .join("\n");
        let new: String = (0..5_000)
            .map(|i| {
                if i % 500 == 0 {
                    format!("line_{i}: UPDATED_payload_value")
                } else {
                    format!("line_{i}: shared_payload_value")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let start = Instant::now();
        let diff = compute_line_diff(&old, &new);
        let elapsed = start.elapsed();

        assert_eq!(diff.stats.added, 10);
        assert_eq!(diff.stats.removed, 10);
        assert!(!diff.used_fallback);
        // Generous ceiling in debug builds on shared CI runners while still catching regressions.
        assert!(
            elapsed.as_millis() < 250,
            "5,000-line diff took {elapsed:?}, expected fast Myers completion"
        );
    }

    #[test]
    fn sanitize_filename_and_format_line_quote_are_safe() {
        assert_eq!(
            sanitize_artifact_filename("../../etc/passwd", Some("rust"), ArtifactKind::Code),
            "passwd.rs"
        );
        assert_eq!(
            sanitize_artifact_filename("crates/shale-core/src/lib.rs", None, ArtifactKind::Code),
            "lib.rs"
        );
        assert_eq!(
            sanitize_artifact_filename("Mermaid Diagram", None, ArtifactKind::Mermaid),
            "Mermaid-Diagram.mmd"
        );
        assert_eq!(
            sanitize_artifact_filename("src/データ.py", None, ArtifactKind::Code),
            "データ.py"
        );
        assert_eq!(
            sanitize_artifact_filename("con", Some("python"), ArtifactKind::Code),
            "con_.py"
        );
        assert_eq!(
            sanitize_artifact_filename("\u{200B}", Some("python"), ArtifactKind::Code),
            "artifact.py"
        );
        let long = sanitize_artifact_filename(&"x".repeat(400), None, ArtifactKind::Html);
        assert!(long.len() < 200 && long.ends_with("x.html"), "{long}");

        let quoted = format_line_quote("src/main.rs", Some("rust"), "a\nb\nc\nd", 2, 3);
        assert!(quoted.contains("Regarding `src/main.rs` (L2-L3):"));
        assert!(quoted.contains("```rust\nb\nc\n```"));
    }

    #[test]
    fn saved_names_keep_only_known_text_and_source_extensions() {
        for (raw, expected) in [
            ("Invoice.pdf.bat", "Invoice.pdf.bat.txt"),
            ("Q3 report.pdf.HTA", "Q3-report.pdf.HTA.txt"),
            ("setup.ps1", "setup.ps1.txt"),
            ("run.CMD", "run.CMD.txt"),
            ("a.vbs", "a.vbs.txt"),
            ("App.desktop", "App.desktop.txt"),
            ("Docs.url", "Docs.url.txt"),
            ("x.library-ms", "x.library-ms.txt"),
            ("go.command", "go.command.txt"),
            ("Site.webloc", "Site.webloc.txt"),
            ("tool.exe", "tool.exe.txt"),
            // Windows drops trailing dots and spaces, which would expose the inner extension.
            ("Invoice.bat. . ", "Invoice.bat.txt"),
            ("Invoice.bat::$DATA", "Invoice.batDATA.txt"),
            // Source files keep their extension unless they pose as a document.
            ("Invoice.pdf.js", "Invoice.pdf.js.txt"),
            ("photo.JPG.html", "photo.JPG.html.txt"),
            ("Statement.xlsm.js", "Statement.xlsm.js.txt"),
            ("photo.heic.js", "photo.heic.js.txt"),
            ("notes.md.js", "notes.md.js.txt"),
            ("Invoice.pdf .js", "Invoice.pdf-.js.txt"),
            ("Invoice.pdf\u{200b}.js", "Invoice.pdf\u{200b}.js.txt"),
            ("Invoice.pdf.test.js", "Invoice.pdf.test.js.txt"),
            ("jquery-3.7.1.min.js", "jquery-3.7.1.min.js"),
            ("vite.config.mjs", "vite.config.mjs"),
            ("app.js", "app.js"),
            ("app.test.js", "app.test.js"),
            ("scripts/deploy.sh", "deploy.sh"),
            ("Main.RS", "Main.RS"),
            ("index.html", "index.html"),
        ] {
            let name = sanitize_artifact_filename(raw, Some("python"), ArtifactKind::Code);
            assert_eq!(name, expected);
            // The engine cleans the name again, without the language, before it writes.
            assert_eq!(
                sanitize_artifact_filename(&name, None, ArtifactKind::Code),
                name
            );
        }
    }

    #[test]
    fn saved_names_never_name_a_windows_device() {
        for (raw, expected) in [
            ("con", "con_.py"),
            ("NUL.txt", "NUL_.txt"),
            ("aux.tar.json", "aux_.tar.json"),
            ("com1.rs", "com1_.rs"),
            ("LPT9.md", "LPT9_.md"),
            ("console.rs", "console.rs"),
            ("com10.rs", "com10.rs"),
        ] {
            let name = sanitize_artifact_filename(raw, Some("python"), ArtifactKind::Code);
            assert_eq!(name, expected);
        }
    }

    #[test]
    fn default_extensions_are_kept_when_a_name_is_cleaned_again() {
        for language in [
            "rust", "ts", "tsx", "js", "jsx", "python", "go", "json", "toml", "yaml", "markdown",
            "sql", "bash", "css", "c", "cpp", "java", "ruby", "xml", "other",
        ] {
            let name = sanitize_artifact_filename("name", Some(language), ArtifactKind::Code);
            assert_eq!(neutralize_extension(&name), name);
        }
        for kind in [
            ArtifactKind::Html,
            ArtifactKind::Svg,
            ArtifactKind::Mermaid,
            ArtifactKind::Diff,
        ] {
            let name = sanitize_artifact_filename("name", None, kind);
            assert_eq!(neutralize_extension(&name), name);
        }
    }
}
