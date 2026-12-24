//! Text of messages as shown: cached bodies, word counts, previews and times.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use chrono::{DateTime, Local, TimeZone, Utc};
use shale_core::{ArtifactRevision, ConversationId, Message, MessageId, estimate_tokens};

use crate::plain_text::strip_markdown_plain;

use super::ShaleUiState;

/// Maximum number of message body `Arc<str>` snapshots retained per active conversation.
/// Keeps visible and recently-scrolled rows zero-copy on 10k-message threads while bounding RSS.
pub(super) const MAX_CACHED_MESSAGE_TEXTS: usize = 256;

/// Cached immutable `Arc<str>` snapshot for a single thread message body so repeated
/// frames pass `SharedString` to `TextView::markdown` in O(1) without deep-cloning
/// `Message::content` and hit `TextViewState::set_element_text`'s pointer-equality fast path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MessageTextEntry {
    pub(super) content: Arc<str>,
    pub(super) content_len: usize,
    content_ptr: usize,
    dirty: bool,
    /// Counts for `content`, computed when first requested and dropped when it changes.
    counts: Option<MessageTextCounts>,
    /// Artifacts in `content`, extracted when first requested and dropped when it changes.
    artifacts: Option<Arc<[ArtifactRevision]>>,
}

/// Word and estimated token counts of one message body, shown in its hover badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MessageTextCounts {
    pub(crate) words: usize,
    pub(crate) tokens: usize,
}

/// Bounded per-conversation cache of immutable `Arc<str>` snapshots for thread messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct MessageTextCache {
    pub(super) conversation_id: Option<ConversationId>,
    pub(super) entries: HashMap<MessageId, MessageTextEntry>,
    order: VecDeque<MessageId>,
    allocations: u64,
    pub(super) count_scans: u64,
    artifact_scans: u64,
}

impl MessageTextCache {
    pub(super) fn clear(&mut self) {
        self.conversation_id = None;
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
    }

    fn sync_conversation(&mut self, conv_id: Option<ConversationId>) {
        if self.conversation_id != conv_id {
            self.entries.clear();
            self.order.clear();
            self.conversation_id = conv_id;
        }
    }

    pub(super) fn mark_dirty(&mut self, msg_id: MessageId) {
        if let Some(entry) = self.entries.get_mut(&msg_id) {
            entry.dirty = true;
        }
    }

    fn get_or_insert(
        &mut self,
        conv_id: Option<ConversationId>,
        msg_id: MessageId,
        content: &str,
    ) -> Arc<str> {
        self.sync_conversation(conv_id);
        let ptr = content.as_ptr() as usize;
        let len = content.len();

        if let Some(entry) = self.entries.get_mut(&msg_id) {
            if !entry.dirty && entry.content_len == len && entry.content_ptr == ptr {
                return Arc::clone(&entry.content);
            }
            entry.content = Arc::from(content);
            entry.content_len = len;
            entry.content_ptr = ptr;
            entry.dirty = false;
            entry.counts = None;
            entry.artifacts = None;
            self.allocations = self.allocations.saturating_add(1);
            return Arc::clone(&entry.content);
        }

        while self.entries.len() >= MAX_CACHED_MESSAGE_TEXTS {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&evicted);
        }

        let shared: Arc<str> = Arc::from(content);
        self.entries.insert(
            msg_id,
            MessageTextEntry {
                content: Arc::clone(&shared),
                content_len: len,
                content_ptr: ptr,
                dirty: false,
                counts: None,
                artifacts: None,
            },
        );
        self.order.push_back(msg_id);
        self.allocations = self.allocations.saturating_add(1);
        shared
    }

    fn counts(
        &mut self,
        conv_id: Option<ConversationId>,
        msg_id: MessageId,
        content: &str,
    ) -> MessageTextCounts {
        // Refreshes the entry first, which drops counts of outdated text.
        self.get_or_insert(conv_id, msg_id, content);
        let cached = self.entries.get(&msg_id).and_then(|entry| entry.counts);
        if let Some(counts) = cached {
            return counts;
        }
        let counts = MessageTextCounts {
            words: word_count(content),
            tokens: estimate_tokens(content),
        };
        self.count_scans = self.count_scans.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(&msg_id) {
            entry.counts = Some(counts);
        }
        counts
    }

    fn artifacts(
        &mut self,
        conv_id: Option<ConversationId>,
        message: &Message,
    ) -> Arc<[ArtifactRevision]> {
        // Refreshes the entry first, which drops artifacts of outdated text.
        self.get_or_insert(conv_id, message.id, &message.content);
        let cached = self
            .entries
            .get(&message.id)
            .and_then(|entry| entry.artifacts.clone());
        if let Some(artifacts) = cached {
            return artifacts;
        }
        let artifacts: Arc<[ArtifactRevision]> =
            shale_core::extract_message_artifacts(message).into();
        self.artifact_scans = self.artifact_scans.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(&message.id) {
            entry.artifacts = Some(Arc::clone(&artifacts));
        }
        artifacts
    }
}

impl ShaleUiState {
    /// Clears cached `Arc<str>` snapshots for thread message bodies and reasoning.
    pub fn invalidate_message_text_cache(&mut self) {
        self.message_text_cache.get_mut().clear();
        self.reasoning_text_cache.get_mut().clear();
    }

    pub(super) fn mark_message_text_dirty(&mut self, msg_id: MessageId) {
        self.message_text_cache.get_mut().mark_dirty(msg_id);
    }

    /// Returns a cached `Arc<str>` snapshot for message `msg_id` on the active conversation
    /// (O(1) clone with stable pointer across frames while unchanged).
    #[must_use]
    pub fn message_content_shared(&self, msg_id: MessageId, content: &str) -> Arc<str> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .get_or_insert(conv_id, msg_id, content)
    }

    /// Returns the word and token counts of message `msg_id` on the active conversation,
    /// scanning `content` only when it changed since the last call.
    #[must_use]
    pub(crate) fn message_text_counts(
        &self,
        msg_id: MessageId,
        content: &str,
    ) -> MessageTextCounts {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .counts(conv_id, msg_id, content)
    }

    /// Returns the artifacts in `message` on the active conversation, extracting them only when
    /// its content changed since the last call.
    #[must_use]
    pub(crate) fn message_artifacts_shared(&self, message: &Message) -> Arc<[ArtifactRevision]> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.message_text_cache
            .borrow_mut()
            .artifacts(conv_id, message)
    }

    /// Returns a cached `Arc<str>` snapshot of the reasoning text of message `msg_id` on the
    /// active conversation, like [`Self::message_content_shared`] does for the body.
    #[must_use]
    pub(crate) fn message_reasoning_shared(&self, msg_id: MessageId, reasoning: &str) -> Arc<str> {
        let conv_id = self.active_tree.as_ref().map(|t| t.conversation().id);
        self.reasoning_text_cache
            .borrow_mut()
            .get_or_insert(conv_id, msg_id, reasoning)
    }

    /// How often visible messages were worked through, for tests of repeated renders:
    /// `[body copies, count scans, artifact scans, reasoning copies]`.
    #[cfg(test)]
    pub(crate) fn message_text_work(&self) -> [u64; 4] {
        let body = self.message_text_cache.borrow();
        [
            body.allocations,
            body.count_scans,
            body.artifact_scans,
            self.reasoning_text_cache.borrow().allocations,
        ]
    }

    /// Number of times a thread message body `Arc<str>` snapshot was allocated (diagnostic/test metric).
    #[must_use]
    pub fn message_content_cache_allocations(&self) -> u64 {
        self.message_text_cache.borrow().allocations
    }

    /// Formats a UTC message timestamp as `HH:MM` for display in message headers.
    ///
    /// Uses [`Self::timestamp_offset`] when explicitly configured; otherwise converts
    /// the stored UTC timestamp into the system's local timezone without mutating it.
    #[must_use]
    pub fn format_message_timestamp(&self, ts: DateTime<Utc>) -> String {
        match self.timestamp_offset {
            Some(offset) => format_message_timestamp_in(ts, &offset),
            None => format_message_timestamp_local(ts),
        }
    }

    /// Formats `now` as the user's calendar day (`YYYY-MM-DD`) for the `{{date}}` built-in.
    ///
    /// Uses the same timezone as [`Self::format_message_timestamp`].
    #[must_use]
    pub fn format_prompt_date(&self, now: DateTime<Utc>) -> String {
        match self.timestamp_offset {
            Some(offset) => now.with_timezone(&offset).date_naive(),
            None => now.with_timezone(&Local).date_naive(),
        }
        .format("%Y-%m-%d")
        .to_string()
    }
}

/// Least source text that a branch-map preview is made from.
const MIN_PREVIEW_SOURCE_BYTES: usize = 4 * 1024;

/// Formats a single-line plain-text branch-map preview by stripping Markdown syntax
/// (headings, blockquotes, list markers, emphasis, inline code, images, links) and
/// collapsing whitespace, truncated cleanly to `max_chars` characters.
#[must_use]
pub fn format_branch_preview(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    // The start of a long message fills the preview. Parsing all of it would delay a frame.
    let head = raw.floor_char_boundary(max_chars.saturating_mul(16).max(MIN_PREVIEW_SOURCE_BYTES));
    let plain = strip_markdown_plain(raw.get(..head).unwrap_or(raw));
    let unlinked = strip_inline_markdown_links(&plain);
    let cleaned = unlinked.replace("~~", "").replace(['*', '_'], "");

    let mut collapsed = String::with_capacity(cleaned.len().min(max_chars.saturating_mul(2)));
    for word in cleaned.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }

    let mut chars = collapsed.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() || head < raw.len() {
        let trimmed = truncated.trim_end();
        format!("{trimmed}…")
    } else {
        truncated
    }
}

/// Replaces inline Markdown links `[label](url)` and images `![alt](url)` with their visible text.
fn strip_inline_markdown_links(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_image = bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[');
        let is_link = bytes[i] == b'[';
        if (is_image || is_link)
            && let Some(start_bracket) = Some(if is_image { i + 1 } else { i })
            && let Some(rel_close) = input.get(start_bracket + 1..).and_then(|s| s.find("]("))
        {
            let label_start = start_bracket + 1;
            let label_end = label_start + rel_close;
            let url_start = label_end + 2;
            if let Some(rel_paren) = input.get(url_start..).and_then(|s| s.find(')')) {
                if let Some(label) = input.get(label_start..label_end) {
                    out.push_str(label);
                }
                i = url_start + rel_paren + 1;
                continue;
            }
        }
        if let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Counts words in a message body.
///
/// Words are whitespace-delimited, except that each Han, Kana, Bopomofo, Hangul, and Thai
/// character counts as one word, because most of those scripts put no spaces between words.
#[must_use]
pub fn word_count(text: &str) -> usize {
    text.split_whitespace().map(words_in_token).sum()
}

/// Counts the words in one whitespace-delimited `token`.
///
/// A token without per-character scripts is one word, whatever its punctuation. In a mixed
/// token such as `"Rust（语言）"`, each run of other letters or digits is one more word and
/// punctuation only separates.
fn words_in_token(token: &str) -> usize {
    if token.is_ascii() {
        return 1;
    }
    let mut per_character_words = 0usize;
    let mut other_runs = 0usize;
    let mut in_other_run = false;
    for ch in token.chars() {
        if extends_previous_character(ch) {
            continue;
        }
        if counts_as_own_word(ch) {
            per_character_words += 1;
            in_other_run = false;
        } else if ch.is_alphanumeric() {
            if !in_other_run {
                other_runs += 1;
            }
            in_other_run = true;
        } else {
            in_other_run = false;
        }
    }
    if per_character_words == 0 {
        1
    } else {
        per_character_words + other_runs
    }
}

/// Whether [`word_count`] counts `ch` as a word by itself.
const fn counts_as_own_word(ch: char) -> bool {
    matches!(
        ch,
        // Thai consonants, vowels written on the line, and repetition signs.
        '\u{0E01}'..='\u{0E30}' | '\u{0E32}' | '\u{0E40}'..='\u{0E46}'
        // Hangul: leading Jamo (one per decomposed syllable), compatibility Jamo, syllables.
        | '\u{1100}'..='\u{115F}' | '\u{3131}'..='\u{318E}' | '\u{A960}'..='\u{A97C}'
        | '\u{AC00}'..='\u{D7A3}'
        // Hiragana and Katakana, including the prolonged sound mark and halfwidth forms.
        | '\u{3041}'..='\u{3096}' | '\u{309D}'..='\u{309F}' | '\u{30A1}'..='\u{30FA}'
        | '\u{30FC}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF66}'..='\u{FF9D}'
        // Bopomofo.
        | '\u{3105}'..='\u{312F}' | '\u{31A0}'..='\u{31BF}'
        // Han ideographs, their iteration and numeral signs, and the supplementary planes.
        | '\u{3005}'..='\u{3007}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFD}'
    )
}

/// Whether `ch` is a mark that [`word_count`] treats as part of the character before it, so
/// that composed and decomposed forms of the same text have the same count.
const fn extends_previous_character(ch: char) -> bool {
    matches!(
        ch,
        // Thai vowel signs and tone marks.
        '\u{0E31}' | '\u{0E33}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}'
        // Vowel and trailing Jamo of a decomposed Hangul syllable.
        | '\u{1160}'..='\u{11FF}' | '\u{D7B0}'..='\u{D7FB}'
        // Combining and halfwidth Kana voicing marks.
        | '\u{3099}' | '\u{309A}' | '\u{FF9E}' | '\u{FF9F}'
    )
}

/// Formats relative elapsed time concisely against an explicit `now` timestamp (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short_at(ts: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
    let secs = (now - ts).num_seconds().max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Formats relative elapsed time concisely for sidebar thread rows (`2m`, `2h`, `3d`).
#[must_use]
pub fn relative_time_short(ts: chrono::DateTime<Utc>) -> String {
    relative_time_short_at(ts, Utc::now())
}

/// Formats a UTC message timestamp as `HH:MM` in an explicit timezone.
///
/// Accepting an explicit [`chrono::TimeZone`] (such as [`chrono::FixedOffset`])
/// keeps timestamp conversion tests deterministic regardless of the host timezone.
#[must_use]
pub fn format_message_timestamp_in<Tz: TimeZone>(ts: DateTime<Utc>, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    ts.with_timezone(tz).format("%H:%M").to_string()
}

/// Formats a UTC message timestamp as `HH:MM` in the user's local timezone.
#[must_use]
pub fn format_message_timestamp_local(ts: DateTime<Utc>) -> String {
    format_message_timestamp_in(ts, &Local)
}
