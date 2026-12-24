//! Finds artifacts in the messages of a chat.

use std::collections::{HashMap, HashSet};

use crate::diff::{ArtifactKind, DetectedArtifact, extract_reply_artifacts};
use crate::ids::MessageId;
use crate::tree::{ConversationTree, Message, MessageStatus};

use super::filename::default_extension;
use super::history::{ArtifactHistory, ArtifactRevision};
use super::matching::{
    LineFingerprint, MAX_REVISION_CANDIDATES, UnnamedBlock, UnnamedHistory, match_unnamed_blocks,
};
use super::{MIN_STRUCTURED_BLOCK_LINES, MIN_SUBSTANTIAL_CODE_LINES};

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
pub(super) fn unnamed_artifact_id(message_id: MessageId, block_index: usize) -> String {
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

pub(super) fn build_artifact_title(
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

pub(super) fn parse_info_lang_and_file(info: Option<&str>) -> (Option<String>, Option<String>) {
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

pub(super) fn count_artifact_lines(content: &str) -> usize {
    if content.is_empty() {
        0
    } else {
        content.split('\n').count()
    }
}
