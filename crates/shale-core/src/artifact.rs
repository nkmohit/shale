//! Pure-Rust artifact extractor, multi-turn revision grouping, and diff helpers.
//!
//! Built on top of [`crate::diff`] and [`crate::markdown`], this module extracts
//! reviewable artifacts (named code fences, substantial code blocks, unified diffs,
//! HTML/SVG/Mermaid diagrams, structured configs, and Markdown documents) along an
//! active [`ConversationTree`] branch and groups successive revisions into
//! [`ArtifactHistory`] (`v1`, `v2`, …).

use std::collections::HashMap;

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

/// Extracts and groups artifacts across an ordered slice of active-branch messages.
#[must_use]
pub fn extract_branch_artifacts(messages: &[&Message]) -> Vec<ArtifactHistory> {
    let mut histories: Vec<ArtifactHistory> = Vec::new();
    let mut key_to_index: HashMap<String, usize> = HashMap::new();

    for msg in messages {
        let detected = extract_reply_artifacts(&msg.content, msg.status == MessageStatus::Complete);
        let mut per_message_unnamed_slot: HashMap<String, usize> = HashMap::new();

        for (block_index, block) in detected.into_iter().enumerate() {
            if !is_extractable_artifact(&block) {
                continue;
            }

            let group_key = compute_group_key(&block, &mut per_message_unnamed_slot);
            let title = build_artifact_title(
                block.kind,
                block.language.as_deref(),
                block.filename.as_deref(),
            );
            let byte_len = block.content.len();

            if let Some(&history_idx) = key_to_index.get(&group_key) {
                if let Some(history) = histories.get_mut(history_idx) {
                    let next_version = history.revisions.len().saturating_add(1);
                    history.kind = block.kind;
                    if block.language.is_some() {
                        history.language = block.language.clone();
                    }
                    if block.filename.is_some() {
                        history.filename = block.filename.clone();
                        history.title = title.clone();
                    }
                    history.revisions.push(ArtifactRevision {
                        version: next_version,
                        message_id: msg.id,
                        block_index,
                        kind: block.kind,
                        language: block.language,
                        filename: block.filename,
                        title,
                        content: block.content,
                        line_count: block.line_count,
                        byte_len,
                        closed: block.closed,
                        start: block.start,
                        end: block.end,
                    });
                }
            } else {
                let revision = ArtifactRevision {
                    version: 1,
                    message_id: msg.id,
                    block_index,
                    kind: block.kind,
                    language: block.language.clone(),
                    filename: block.filename.clone(),
                    title: title.clone(),
                    content: block.content,
                    line_count: block.line_count,
                    byte_len,
                    closed: block.closed,
                    start: block.start,
                    end: block.end,
                };
                let idx = histories.len();
                key_to_index.insert(group_key.clone(), idx);
                histories.push(ArtifactHistory {
                    id: group_key,
                    title,
                    kind: block.kind,
                    language: block.language,
                    filename: block.filename,
                    revisions: vec![revision],
                });
            }
        }
    }

    histories
}

/// Extracts reviewable artifacts contained in a single [`Message`] (for rendering
/// compact clickable artifact pills on assistant messages).
#[must_use]
pub fn extract_message_artifacts(message: &Message) -> Vec<ArtifactRevision> {
    extract_reply_artifacts(&message.content, message.status == MessageStatus::Complete)
        .into_iter()
        .enumerate()
        .filter(|(_, block)| is_extractable_artifact(block))
        .map(|(block_index, block)| {
            let title = build_artifact_title(
                block.kind,
                block.language.as_deref(),
                block.filename.as_deref(),
            );
            let byte_len = block.content.len();
            ArtifactRevision {
                version: 1,
                message_id: message.id,
                block_index,
                kind: block.kind,
                language: block.language,
                filename: block.filename,
                title,
                content: block.content,
                line_count: block.line_count,
                byte_len,
                closed: block.closed,
                start: block.start,
                end: block.end,
            }
        })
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

fn compute_group_key(
    block: &DetectedArtifact,
    per_message_unnamed_slot: &mut HashMap<String, usize>,
) -> String {
    if let Some(ref filename) = block.filename {
        let normalized = normalize_filename(filename);
        if !normalized.is_empty() {
            return format!("file:{normalized}");
        }
    }

    let base_bucket = match block.kind {
        ArtifactKind::Html => "kind:html".to_owned(),
        ArtifactKind::Svg => "kind:svg".to_owned(),
        ArtifactKind::Mermaid => "kind:mermaid".to_owned(),
        ArtifactKind::Diff => "kind:diff".to_owned(),
        ArtifactKind::Code => {
            let lang = block.language.as_deref().unwrap_or("text");
            format!("lang:{lang}")
        }
    };

    let slot = per_message_unnamed_slot
        .entry(base_bucket.clone())
        .or_insert(0);
    let current_slot = *slot;
    *slot = slot.saturating_add(1);

    format!("{base_bucket}#{current_slot}")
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
