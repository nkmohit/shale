//! Finds text in the open branch.

use super::{ConversationTree, InChatMatch};

impl ConversationTree {
    /// Searches all messages on the current active path for case-insensitive occurrences
    /// of `query`, returning ordered [`InChatMatch`] entries with non-overlapping UTF-8
    /// byte offsets.
    ///
    /// Performs zero per-message heap allocations during matching (using a stack-allocated
    /// case-insensitive Boyer-Moore-Horspool matcher when `query` is pure ASCII and a
    /// streaming `char::to_lowercase` matcher for non-ASCII Unicode queries).
    #[must_use]
    pub fn find_in_active_path(&self, query: &str) -> Vec<InChatMatch> {
        if query.is_empty() {
            return Vec::new();
        }
        let Some(active_leaf) = self.conversation.active_leaf else {
            return Vec::new();
        };
        let total = self.messages.len();
        if total == 0 || !self.messages.contains_key(&active_leaf) {
            return Vec::new();
        }

        let mut results = Vec::new();
        let mut path_len = 0usize;

        if query.is_ascii() {
            let mut stack_buf = [0u8; 128];
            let heap_buf: Vec<u8>;
            let needle_lower: &[u8] = if query.len() <= stack_buf.len() {
                for (dst, &src) in stack_buf.iter_mut().zip(query.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                &stack_buf[..query.len()]
            } else {
                heap_buf = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
                &heap_buf
            };

            let matcher = AsciiCaseInsensitiveMatcher::new(needle_lower);
            let mut cursor = Some(active_leaf);
            while let Some(id) = cursor {
                if path_len >= total {
                    break;
                }
                let Some(msg) = self.messages.get(&id) else {
                    break;
                };
                let offsets = matcher.find_all(&msg.content);
                if !offsets.is_empty() {
                    let match_count = offsets.len();
                    results.push(InChatMatch {
                        message_id: msg.id,
                        path_index: path_len,
                        byte_offsets: offsets,
                        match_count,
                    });
                }
                path_len += 1;
                cursor = msg.parent_id;
            }
        } else {
            let needle_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
            if needle_lower.is_empty() {
                return Vec::new();
            }
            let mut cursor = Some(active_leaf);
            while let Some(id) = cursor {
                if path_len >= total {
                    break;
                }
                let Some(msg) = self.messages.get(&id) else {
                    break;
                };
                let offsets = find_unicode_case_insensitive_offsets(&msg.content, &needle_lower);
                if !offsets.is_empty() {
                    let match_count = offsets.len();
                    results.push(InChatMatch {
                        message_id: msg.id,
                        path_index: path_len,
                        byte_offsets: offsets,
                        match_count,
                    });
                }
                path_len += 1;
                cursor = msg.parent_id;
            }
        }

        // Convert leaf-to-root order and indices back into root-to-leaf order.
        results.reverse();
        let last_idx = path_len.saturating_sub(1);
        for hit in &mut results {
            hit.path_index = last_idx.saturating_sub(hit.path_index);
        }

        results
    }
}

/// Stack-allocated ASCII case-insensitive Boyer-Moore-Horspool matcher.
struct AsciiCaseInsensitiveMatcher<'a> {
    needle_lower: &'a [u8],
    last_lo: u8,
    last_hi: u8,
    skip: [usize; 256],
}

impl<'a> AsciiCaseInsensitiveMatcher<'a> {
    fn new(needle_lower: &'a [u8]) -> Self {
        let nlen = needle_lower.len();
        let mut skip = [nlen; 256];
        if nlen > 1 {
            let last_idx = nlen - 1;
            for (idx, &b) in needle_lower[..last_idx].iter().enumerate() {
                let shift = last_idx - idx;
                skip[b as usize] = shift;
                skip[b.to_ascii_uppercase() as usize] = shift;
            }
        }
        let last_lo = needle_lower.last().copied().unwrap_or(0);
        let last_hi = last_lo.to_ascii_uppercase();
        Self {
            needle_lower,
            last_lo,
            last_hi,
            skip,
        }
    }

    fn find_all(&self, haystack: &str) -> Vec<usize> {
        let nlen = self.needle_lower.len();
        let hbytes = haystack.as_bytes();
        if nlen == 0 || hbytes.len() < nlen {
            return Vec::new();
        }

        let mut offsets = Vec::new();
        if nlen == 1 {
            let lo = self.last_lo;
            let hi = self.last_hi;
            let mut idx = 0;
            while idx < hbytes.len() {
                let b = hbytes[idx];
                if b == lo || b == hi {
                    offsets.push(idx);
                }
                idx += 1;
            }
            return offsets;
        }

        let last_idx = nlen - 1;
        let last_start = hbytes.len() - nlen;
        let mut i = 0usize;

        while i <= last_start {
            let last_byte = hbytes[i + last_idx];
            if (last_byte == self.last_lo || last_byte == self.last_hi)
                && hbytes[i..i + last_idx].eq_ignore_ascii_case(&self.needle_lower[..last_idx])
            {
                offsets.push(i);
                i += nlen;
            } else {
                i += self.skip[last_byte as usize];
            }
        }

        offsets
    }
}

fn find_unicode_case_insensitive_offsets(haystack: &str, needle_lower: &[char]) -> Vec<usize> {
    if needle_lower.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    let first_needle = needle_lower[0];
    let mut offsets = Vec::new();
    let mut skip_until = 0usize;

    for (start_byte, ch) in haystack.char_indices() {
        if start_byte < skip_until {
            continue;
        }
        let mut lower_iter = ch.to_lowercase();
        if lower_iter.next() != Some(first_needle) {
            continue;
        }
        if let Some(matched_bytes) = match_unicode_at(&haystack[start_byte..], needle_lower) {
            offsets.push(start_byte);
            skip_until = start_byte + matched_bytes;
        }
    }

    offsets
}

fn match_unicode_at(haystack_tail: &str, needle_lower: &[char]) -> Option<usize> {
    let mut needle_idx = 0usize;
    for (byte_offset, ch) in haystack_tail.char_indices() {
        for lc in ch.to_lowercase() {
            if needle_idx >= needle_lower.len() || lc != needle_lower[needle_idx] {
                return None;
            }
            needle_idx += 1;
        }
        if needle_idx == needle_lower.len() {
            return Some(byte_offset + ch.len_utf8());
        }
    }
    None
}

pub(super) fn snippet_preview(content: &str, max_chars: usize) -> String {
    let first_line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}
