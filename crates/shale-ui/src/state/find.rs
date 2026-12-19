//! In-Chat Find occurrence indexing and Unicode case-insensitive range search.

use std::collections::HashMap;
use std::ops::Range;

use shale_core::MessageId;

use super::{InChatFindField, InChatFindMatch, ShaleUiState};

impl ShaleUiState {
    /// Recomputes every case-insensitive occurrence along the active branch for In-Chat Find.
    ///
    /// Scans each message's collapsible `reasoning` (if present) followed by `content`,
    /// preserving top-to-bottom visual reading order so `1 / N` counts every occurrence
    /// across all messages rather than just matching message rows.
    ///
    /// Also builds an O(1) `MessageId -> Range<usize>` index and a sorted list of matched
    /// row indices so rendering visible rows and targeted scroller remeasurement avoid
    /// scanning the full match list or remeasuring unaffected rows.
    pub fn recompute_in_chat_find_matches(&mut self) {
        let query = self.in_chat_find_query.trim();
        if query.is_empty() {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
            return;
        }

        let lower_needle = lowercase_find_needle(query);
        if lower_needle.is_empty() {
            self.in_chat_find_matches.clear();
            self.in_chat_find_matches_by_message.clear();
            self.in_chat_find_matched_rows.clear();
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
            return;
        }

        let mut matches = Vec::new();
        let mut by_message: HashMap<MessageId, Range<usize>> = HashMap::new();
        let mut matched_rows: Vec<usize> = Vec::new();
        let mut lower_buf = String::new();

        for (row_ix, msg) in self.active_messages().iter().enumerate() {
            let msg_start = matches.len();
            if let Some(reasoning) = msg.reasoning.as_deref() {
                find_case_insensitive_ranges_with_needle(
                    reasoning,
                    query,
                    &lower_needle,
                    &mut lower_buf,
                    |range| {
                        matches.push(InChatFindMatch {
                            row_ix,
                            message_id: msg.id,
                            field: InChatFindField::Reasoning,
                            start: range.start,
                            end: range.end,
                        });
                    },
                );
            }
            find_case_insensitive_ranges_with_needle(
                &msg.content,
                query,
                &lower_needle,
                &mut lower_buf,
                |range| {
                    matches.push(InChatFindMatch {
                        row_ix,
                        message_id: msg.id,
                        field: InChatFindField::Content,
                        start: range.start,
                        end: range.end,
                    });
                },
            );
            let msg_end = matches.len();
            if msg_end > msg_start {
                by_message.insert(msg.id, msg_start..msg_end);
                matched_rows.push(row_ix);
            }
        }

        self.in_chat_find_matches = matches;
        self.in_chat_find_matches_by_message = by_message;
        self.in_chat_find_matched_rows = matched_rows;
        if self.in_chat_find_matches.is_empty() {
            self.in_chat_find_current = 0;
            self.highlighted_message_id = None;
        } else {
            if self.in_chat_find_current >= self.in_chat_find_matches.len() {
                self.in_chat_find_current = 0;
            }
            self.highlighted_message_id = self
                .in_chat_find_matches
                .get(self.in_chat_find_current)
                .map(|m| m.message_id);
        }
    }

    /// Returns the currently active In-Chat Find occurrence, if any.
    #[must_use]
    pub fn current_in_chat_find_match(&self) -> Option<InChatFindMatch> {
        self.in_chat_find_matches
            .get(self.in_chat_find_current)
            .copied()
    }

    /// Returns `(global_match_index, byte_range)` for every In-Chat Find occurrence
    /// inside `msg_id`'s specified text `field`, in ascending byte order.
    ///
    /// Uses the `MessageId -> Range<usize>` index for O(1) lookup on non-matching rows
    /// and O(matches in this message) on matching rows.
    #[must_use]
    pub fn in_chat_find_matches_for_message(
        &self,
        msg_id: MessageId,
        field: InChatFindField,
    ) -> Vec<(usize, Range<usize>)> {
        let Some(range) = self.in_chat_find_matches_by_message.get(&msg_id).cloned() else {
            return Vec::new();
        };
        let Some(slice) = self.in_chat_find_matches.get(range.clone()) else {
            return Vec::new();
        };
        slice
            .iter()
            .enumerate()
            .filter(|(_, m)| m.field == field)
            .map(|(offset, m)| (range.start + offset, m.byte_range()))
            .collect()
    }
}

/// Normalizes Greek final sigma (`'ς'`, U+03C2) to standard lowercase sigma (`'σ'`, U+03C3)
/// so `"ΟΔΟΣ"`, `"οδος"`, and `"οδοσ"` all match each other under per-character lowercasing.
#[inline]
fn normalize_lowercase_char(c: char) -> char {
    if c == 'ς' { 'σ' } else { c }
}

/// Lowercases a trimmed search query consistently per character (matching the haystack
/// lowercasing path) with Greek final-sigma normalization (`ς` → `σ`).
fn lowercase_find_needle(trimmed_query: &str) -> String {
    if trimmed_query.is_ascii() {
        return trimmed_query.to_ascii_lowercase();
    }
    trimmed_query
        .chars()
        .flat_map(char::to_lowercase)
        .map(normalize_lowercase_char)
        .collect()
}

/// Internal streaming matcher shared by [`find_case_insensitive_ranges`] and
/// [`ShaleUiState::recompute_in_chat_find_matches`]. Reuses `lower_buf` across calls
/// and avoids allocating a byte-offset map whenever every character in `haystack`
/// preserves its UTF-8 byte length upon lowercasing (the overwhelmingly common case
/// even for non-ASCII LLM output containing em-dashes, smart quotes, or emoji).
fn find_case_insensitive_ranges_with_needle(
    haystack: &str,
    trimmed_query: &str,
    lower_needle: &str,
    lower_buf: &mut String,
    mut on_match: impl FnMut(Range<usize>),
) {
    if trimmed_query.is_empty() || lower_needle.is_empty() || haystack.is_empty() {
        return;
    }

    if haystack.is_ascii() && trimmed_query.is_ascii() {
        lower_buf.clear();
        lower_buf.reserve(haystack.len().saturating_sub(lower_buf.capacity()));
        lower_buf.push_str(haystack);
        lower_buf.make_ascii_lowercase();
        for (start, matched) in lower_buf.match_indices(lower_needle) {
            on_match(start..(start + matched.len()));
        }
        return;
    }

    lower_buf.clear();
    lower_buf.reserve(haystack.len().saturating_sub(lower_buf.capacity()));

    // Lazily allocated only if a character's lowercased form changes UTF-8 byte length
    // or expands into multiple characters (e.g. `'İ'` -> `"i\u{307}"`).
    // Stores `(orig_start, orig_end)` as `u32` pairs (half the size of `(usize, usize)`).
    let mut byte_map: Option<Vec<(u32, u32)>> = None;

    for (orig_start, ch) in haystack.char_indices() {
        let orig_len = ch.len_utf8();
        let orig_end = orig_start + orig_len;
        let before = lower_buf.len();
        let mut lower_count = 0usize;
        for lc in ch.to_lowercase() {
            lower_buf.push(normalize_lowercase_char(lc));
            lower_count += 1;
        }
        let added = lower_buf.len() - before;

        if byte_map.is_none() && (lower_count != 1 || added != orig_len) {
            // Backfill 1:1 char spans for the prefix `[0..orig_start]` where every
            // prior char mapped 1:1 with identical UTF-8 byte length.
            let mut map = Vec::with_capacity(haystack.len().max(lower_buf.len()));
            for (prev_start, prev_ch) in haystack[..orig_start].char_indices() {
                let prev_len = prev_ch.len_utf8();
                let (Ok(ps), Ok(pe)) = (
                    u32::try_from(prev_start),
                    u32::try_from(prev_start + prev_len),
                ) else {
                    return;
                };
                for _ in 0..prev_len {
                    map.push((ps, pe));
                }
            }
            byte_map = Some(map);
        }

        if let Some(map) = byte_map.as_mut() {
            let (Ok(os), Ok(oe)) = (u32::try_from(orig_start), u32::try_from(orig_end)) else {
                return;
            };
            for _ in 0..added {
                map.push((os, oe));
            }
        }
    }

    let Some(byte_map) = byte_map else {
        // Every character mapped 1:1 with identical UTF-8 byte length, so byte offsets
        // and char boundaries in `lower_buf` match `haystack` identically.
        for (start, matched) in lower_buf.match_indices(lower_needle) {
            let end = start + matched.len();
            if start < end && haystack.is_char_boundary(start) && haystack.is_char_boundary(end) {
                on_match(start..end);
            }
        }
        return;
    };

    let mut last_end = 0usize;
    for (lo_start, matched) in lower_buf.match_indices(lower_needle) {
        let lo_end = lo_start + matched.len();
        let Some(&(orig_start, _)) = byte_map.get(lo_start) else {
            continue;
        };
        let Some(&(_, orig_end)) = lo_end.checked_sub(1).and_then(|idx| byte_map.get(idx)) else {
            continue;
        };
        let orig_start = orig_start as usize;
        let orig_end = orig_end as usize;
        if orig_start >= orig_end
            || orig_start < last_end
            || !haystack.is_char_boundary(orig_start)
            || !haystack.is_char_boundary(orig_end)
        {
            continue;
        }
        last_end = orig_end;
        on_match(orig_start..orig_end);
    }
}

/// Finds all non-overlapping, case-insensitive occurrences of `query` in `haystack`,
/// returning valid UTF-8 byte ranges in the original `haystack` string.
///
/// Performs per-character lowercase matching with Greek final-sigma normalization (`ς` → `σ`),
/// not full Unicode case folding (e.g., `ß` vs `SS`). Handles Unicode lowercase mappings that
/// change UTF-8 byte length (e.g., `'İ'` → `"i\u{307}"`) by lazily tracking each lowercased
/// byte back to its originating character span in `haystack`.
#[must_use]
pub fn find_case_insensitive_ranges(haystack: &str, query: &str) -> Vec<Range<usize>> {
    let trimmed = query.trim();
    if trimmed.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let lower_needle = lowercase_find_needle(trimmed);
    let mut lower_buf = String::new();
    let mut ranges = Vec::new();
    find_case_insensitive_ranges_with_needle(
        haystack,
        trimmed,
        &lower_needle,
        &mut lower_buf,
        |range| ranges.push(range),
    );
    ranges
}
