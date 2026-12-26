//! State of the local knowledge base, its index runs, and the citations of a reply.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::ConversationId;
use crate::tree::web_origin;
use crate::web_search::BUILTIN_WEB_SERVER_ID;

/// Summary of a registered local knowledge folder surfaced to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFolderSummary {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub enabled: bool,
    pub doc_count: u64,
    pub chunk_count: u64,
    /// Chunks with a semantic vector for the configured embedding model, or
    /// `None` when semantic embeddings are not configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_chunk_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_indexed_at: Option<DateTime<Utc>>,
    /// What the last completed index run left out (`None` before the first run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_report: Option<KnowledgeIndexReport>,
    #[serde(default)]
    pub index_state: KnowledgeIndexState,
    /// Approximate database space used by the index, once a run has measured it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
}

/// Whether a knowledge folder has a usable, current index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "message", rename_all = "snake_case")]
pub enum KnowledgeIndexState {
    /// No index run has ever completed, for example because the first was interrupted.
    #[default]
    Never,
    /// The first index was stopped or cut off, and does not continue by itself.
    Stopped,
    /// An index run waits for another one to end.
    Queued,
    /// An index run is in progress.
    Indexing,
    /// The last index run completed.
    Ready,
    /// The last run did not find the folder's files at its path, for example because
    /// its drive is disconnected. The earlier index was kept.
    Unreachable,
    /// The last index run since the app started failed, with the reason.
    Failed(String),
}

/// Progress of one queued or running knowledge folder index. `total` is `0` until
/// the folder has been scanned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeIndexRun {
    pub folder_id: String,
    pub done: usize,
    pub total: usize,
}

/// Why an eligible file in a knowledge folder was not indexed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeSkipReason {
    /// Larger than the per-file size cap.
    TooLarge,
    /// Is a binary file, not text in any supported encoding.
    Binary,
    /// Holds no visible text.
    Empty,
    /// Could not be opened or read, for example locked, access denied, or on a
    /// drive that disappeared during the run.
    Unreadable,
    /// Was read, but no text could be extracted, for example an image-only PDF.
    ExtractFailed,
    /// Its content lives only in cloud storage, and reading it would download it.
    OnlineOnly,
    /// An ignore file that is online-only or cannot be read. Its directory is not
    /// scanned, because files the user excluded could end up in the index.
    IgnoreFileUnavailable,
    /// The name is not valid Unicode, so the index cannot store the path.
    UnsupportedName,
    /// A directory nested deeper than the scan goes.
    TooDeep,
}

impl KnowledgeSkipReason {
    /// Short explanation shown next to the file path.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TooLarge => "Larger than 2 MiB",
            Self::Binary => "Binary file or unsupported text encoding",
            Self::Empty => "No text in the file",
            Self::Unreadable => "Could not be read (for example locked or access denied)",
            Self::ExtractFailed => "No text could be extracted",
            Self::OnlineOnly => "Online-only, not downloaded",
            Self::IgnoreFileUnavailable => {
                "Folder not scanned: this ignore file is online-only or could not be read"
            }
            Self::UnsupportedName => "Name is not valid Unicode",
            Self::TooDeep => "Folder is nested too deeply",
        }
    }

    /// Whether the obstacle says nothing about the file's content, so passages
    /// indexed from it earlier are still worth keeping.
    #[must_use]
    pub const fn is_temporary(self) -> bool {
        matches!(
            self,
            Self::Unreadable | Self::OnlineOnly | Self::IgnoreFileUnavailable
        )
    }
}

/// One file (or directory, with a trailing `/`) left out of an index run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeSkippedFile {
    /// Forward-slash-normalized path relative to the knowledge folder root.
    pub relative_path: String,
    pub reason: KnowledgeSkipReason,
    /// Whether passages from an earlier run, of this file or of files in this
    /// directory, are still in the index and can appear in answers.
    #[serde(default)]
    pub earlier_passages_kept: bool,
}

impl KnowledgeSkippedFile {
    /// Text shown next to the path: the reason, and whether answers can still
    /// quote what an earlier run indexed.
    #[must_use]
    pub fn status_text(&self) -> String {
        let reason = self.reason.label();
        if self.earlier_passages_kept {
            format!("{reason} · last indexed version still used")
        } else {
            reason.to_owned()
        }
    }
}

/// What the last index run of a knowledge folder left out, and why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeIndexReport {
    /// Files left out, at most [`KnowledgeIndexReport::MAX_LISTED_FILES`].
    pub skipped_files: Vec<KnowledgeSkippedFile>,
    /// Files that could not be indexed, not counting online-only ones.
    pub failed_count: usize,
    /// Online-only files that were not downloaded.
    pub online_only_count: usize,
    /// Whether files were left out because the folder is over a size limit.
    pub truncated: bool,
    /// Eligible files found. A lower bound when `scan_incomplete` is set.
    pub eligible_files: usize,
    /// Whether the scan stopped before it had visited the whole folder.
    pub scan_incomplete: bool,
    /// Approximate database space the folder's index used after the run (`None` in
    /// reports of versions that did not measure it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_bytes: Option<u64>,
    /// Volume that held the folder. Can change when the computer restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<u64>,
    /// Whether a later run did not find the folder's files and changed nothing. The
    /// other fields then still describe the last completed run.
    #[serde(default)]
    pub unreachable: bool,
    /// When the folder itself was created, in nanoseconds since 1970. It tells whether
    /// the same folder is still at the path, where the file system records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_created: Option<u64>,
    /// Set before an interrupted first index continues by itself, and when the user
    /// stops one, so that it does not start by itself again. A completed run resets it.
    #[serde(default)]
    pub resume_tried: bool,
}

impl KnowledgeIndexReport {
    /// Upper bound on listed paths, so a folder full of unusable files cannot
    /// bloat the database row or the event sent to every window.
    pub const MAX_LISTED_FILES: usize = 200;
}

/// A folder the user dropped or pasted, waiting for them to confirm that it may
/// be registered as a knowledge source and indexed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeFolderProposal {
    /// Canonical folder path to pass to [`AppCommand::AddKnowledgeFolder`].
    pub path: String,
    pub name: String,
    /// Upper bound on the files that indexing would cover.
    pub file_count: usize,
    /// `true` when the folder reached the per-folder file limit, so any further
    /// files would be left out.
    pub file_limit_reached: bool,
}

/// One conversation's explicit choice for a knowledge folder, taking precedence
/// over the folder's default ([`KnowledgeFolderSummary::enabled`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationKnowledgeOverride {
    pub conversation_id: ConversationId,
    pub folder_id: String,
    pub enabled: bool,
}

/// How a cited file compares with the version that a reply was based on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeFileStatus {
    /// Not checked, or the file could not be read.
    #[default]
    Unknown,
    Unchanged,
    Changed,
    /// The file does not exist any more, or its folder cannot be reached.
    Missing,
    /// The folder is not registered in Local Knowledge on this computer.
    FolderRemoved,
}

/// Single knowledge passage or web page citation attached to an assistant turn.
///
/// Saved with the reply in [`crate::Message::citations`]. The saved copy has the
/// plain name of the folder and a shortened excerpt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeCitation {
    /// 1-indexed citation number (`[1]`, `[2]`, …).
    pub citation_index: usize,
    /// Owning knowledge folder identifier.
    pub folder_id: String,
    /// Display name of the owning knowledge folder, or `Web` for web citations.
    #[serde(default)]
    pub folder_name: String,
    /// Forward-slash-normalized path relative to the knowledge folder root, or
    /// the page title for web citations.
    pub relative_path: String,
    /// 1-indexed inclusive starting line number.
    pub start_line: usize,
    /// 1-indexed inclusive ending line number.
    pub end_line: usize,
    /// Retrieved passage text corresponding to `start_line..=end_line`.
    pub excerpt: String,
    /// Combined hybrid retrieval score (higher is more relevant).
    pub score: f32,
    /// Source page for web citations; `None` for local knowledge passages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Content hash of the whole file when it was indexed for this reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_hash: Option<String>,
    /// State of the file now. Found out again whenever a conversation is opened,
    /// so it is never saved or exported.
    #[serde(skip)]
    pub file_status: KnowledgeFileStatus,
}

impl KnowledgeCitation {
    /// Longest excerpt saved with a reply. It is enough to recognise the passage
    /// after its file has changed, without keeping a second copy of the file.
    pub const MAX_SAVED_EXCERPT_CHARS: usize = 500;

    /// Highest citation number. Numbers continue after the web sources of earlier
    /// messages, so they can be far above the number of sources of one reply.
    pub const MAX_INDEX: usize = 1023;

    /// Longest folder name, path, or page title in an export or import.
    const MAX_PORTABLE_NAME_CHARS: usize = 1024;

    /// Longest folder id or file hash in an export or import. Shale's own ones are
    /// shorter than 40 characters.
    const MAX_PORTABLE_ID_CHARS: usize = 128;

    /// Cuts `excerpt` to [`Self::MAX_SAVED_EXCERPT_CHARS`], ending it with `…`.
    pub fn shorten_excerpt(&mut self) {
        shorten(&mut self.excerpt, Self::MAX_SAVED_EXCERPT_CHARS);
    }

    /// The citations of one message that can be written to a file for others, or
    /// accepted from one, each made safe by [`Self::into_portable`].
    ///
    /// Numbers that Shale cannot have given are left out, and so is every repeated
    /// number, because the number identifies a source within its reply. This also
    /// limits a message to [`Self::MAX_INDEX`] citations.
    #[must_use]
    pub fn portable_list(citations: &[Self]) -> Vec<Self> {
        let mut used = HashSet::new();
        citations
            .iter()
            .filter(|cite| (1..=Self::MAX_INDEX).contains(&cite.citation_index))
            .cloned()
            .filter_map(Self::into_portable)
            .filter(|cite| used.insert(cite.citation_index))
            .collect()
    }

    /// Removes what must not leave this computer, or must not be trusted when it comes
    /// from another one: paths outside the folder, all of a web address but its scheme
    /// and host (the rest can be a secret link, see [`crate::Attachment::redacted_path`]),
    /// invisible characters that can make one name look like another, overlong text,
    /// and a score that JSON cannot represent.
    ///
    /// Returns `None` for a web page whose address is not a valid `http(s)` one.
    /// Applying this twice gives the same result as once.
    pub(super) fn into_portable(mut self) -> Option<Self> {
        // Characters are removed first, because they could hide a `..` from the path rule.
        let name = single_line(&self.relative_path);
        if let Some(url) = &self.url {
            let origin = web_origin(&single_line(url)).filter(|origin| is_plain_origin(origin))?;
            self.relative_path = title_without_address(&name, &origin);
            self.url = Some(origin);
            self.folder_id = BUILTIN_WEB_SERVER_ID.to_owned();
            self.folder_name = "Web".to_owned();
            self.file_hash = None;
        } else {
            self.relative_path = if is_path_below_folder(&name) {
                name
            } else {
                last_path_part(&name)
            };
            self.folder_name = last_path_part(&single_line(&self.folder_name));
            self.folder_id = single_line(&self.folder_id);
            shorten(&mut self.folder_id, Self::MAX_PORTABLE_ID_CHARS);
            self.file_hash = self.file_hash.filter(|hash| {
                hash.len() <= Self::MAX_PORTABLE_ID_CHARS
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
        }
        shorten(&mut self.relative_path, Self::MAX_PORTABLE_NAME_CHARS);
        shorten(&mut self.folder_name, Self::MAX_PORTABLE_NAME_CHARS);
        self.excerpt
            .retain(|c| matches!(c, '\n' | '\t') || !is_control_or_direction(c));
        self.shorten_excerpt();
        if !self.score.is_finite() {
            self.score = 0.0;
        }
        Some(self)
    }
}

/// Cuts `text` to `max` characters, ending it with `…`.
fn shorten(text: &mut String, max: usize) {
    if text.chars().nth(max).is_some() {
        *text = text.chars().take(max - 1).chain(['…']).collect();
    }
}

/// Whether `c` is a control character, a line separator, or an invisible character that
/// changes the direction of text, so that a name can look like another one.
fn is_control_or_direction(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn single_line(text: &str) -> String {
    text.chars()
        .filter(|c| !is_control_or_direction(*c))
        .collect()
}

/// Whether `origin`, a `scheme://host[:port]`, has only characters that a host can have.
fn is_plain_origin(origin: &str) -> bool {
    // A DNS name has at most 253 characters.
    origin.len() <= 300
        && origin.split_once("://").is_some_and(|(_, host)| {
            host.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
        })
}

/// Returns `title` without the rest of an address. A page without a title is named by its
/// whole address, and a fetched page by its host and path.
fn title_without_address(title: &str, origin: &str) -> String {
    if title.trim().is_empty() {
        return origin.to_owned();
    }
    if let Some(title_origin) = web_origin(title) {
        return title_origin;
    }
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => authority,
    };
    match title.split_once('/') {
        Some((start, _)) if start.eq_ignore_ascii_case(host) => format!("{start}/…"),
        _ => title.to_owned(),
    }
}

/// Removes `C:` from the start of a path part. On Windows, joining such a part replaces
/// the whole path before it.
fn without_drive(mut part: &str) -> &str {
    while let [letter, b':', ..] = part.as_bytes()
        && letter.is_ascii_alphabetic()
    {
        part = &part[2..];
    }
    part
}

/// Whether `path` is a plain `dir/file` path, in the form that indexing stores.
/// Checked as text, because a file may come from another operating system.
fn is_path_below_folder(path: &str) -> bool {
    !path.contains('\\')
        && !path.starts_with("~/")
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && without_drive(part) == part)
}

/// Whether `path` is a safe forward-slash relative path inside a knowledge folder.
///
/// Rejects empty paths, absolute or home-relative paths, backslashes, drive prefixes,
/// `.`/`..` segments, empty segments, and control/direction-override characters.
#[must_use]
pub fn is_safe_knowledge_relative_path(path: &str) -> bool {
    !path.chars().any(is_control_or_direction) && is_path_below_folder(path)
}

fn last_path_part(path: &str) -> String {
    path.split(['/', '\\'])
        .map(without_drive)
        .rfind(|part| !matches!(*part, "" | "." | ".."))
        .unwrap_or_default()
        .to_owned()
}

/// Live `@knowledge` passage preview hit returned for composer autocomplete.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgePreviewHit {
    pub folder_id: String,
    pub folder_name: String,
    pub relative_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub excerpt: String,
    pub score: f32,
}
