//! Cached, bounded preview of MCP tool-call outputs for thread rendering.
//!
//! Tool outputs can be up to hundreds of kilobytes. Rendering a collapsed tool
//! card must never touch or clone `output.content`, and an expanded card must
//! neither clone the full payload on every frame nor push hundreds of kilobytes
//! into GPUI's text layout engine.
//!
//! The text comes from a server that may want to mislead the reader, so hidden and
//! direction-changing characters are shown as chips. Codes for terminal colors are
//! left out. The card's copy action still gives the stored text.
//!
//! This module caches UTF-8-safe capped [`SharedString`] (`Arc<str>`-backed)
//! previews keyed by `(ToolCallId, O(1) content fingerprint)` so repeated
//! frames perform only an atomic refcount bump.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui_kit::SharedString;
use shale_core::{ToolCallId, reveal_hidden_chars, strip_terminal_codes};

use super::approval_args::revealed_chars_label;
use crate::theme::format_bytes;

/// Hard cap on UTF-8 bytes of the output rendered inside an expanded tool-output box.
///
/// Half of it comes from the start and half from the end, where commands print their
/// errors and exit status. Larger outputs remain intact in memory/storage and can be copied in full via
/// the card's copy action.
pub const MAX_EXPANDED_OUTPUT_PREVIEW_BYTES: usize = 16 * 1024;

/// Room kept inside the cap for the line that says how much was left out.
const OMISSION_MARKER_BYTES: usize = 64;

/// How far a cut may move to fall on a line break.
const MAX_CUT_SHIFT_BYTES: usize = 256;

/// Bytes sampled from the start and end of `content` for the O(1) fingerprint.
const FINGERPRINT_EDGE_BYTES: usize = 128;

/// Cached display preview of one tool call's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutputPreview {
    /// Capped preview text, safe to show, backed by `SharedString` (`Arc<str>`).
    pub text: SharedString,
    /// Full byte length of the underlying tool output.
    pub total_bytes: usize,
    /// Number of bytes at the start of the underlying output that `text` covers.
    pub head_bytes: usize,
    /// Number of bytes at its end that `text` covers. Zero when nothing was left out.
    pub tail_bytes: usize,
    /// Hidden characters that `text` shows as chips.
    pub revealed_chars: usize,
    /// `true` when `text` is not exactly the stored output.
    pub differs_from_output: bool,
    /// `true` when the middle of the output was left out.
    pub truncated: bool,
}

impl ToolOutputPreview {
    /// Returns a human-readable notice when the expanded output was capped.
    #[must_use]
    pub(crate) fn truncation_label(&self) -> Option<String> {
        if !self.truncated {
            return None;
        }
        let hidden = self.total_bytes - self.head_bytes - self.tail_bytes;
        Some(format!(
            "Showing first {} and last {} of {} ({} hidden)",
            format_bytes(self.head_bytes as u64),
            format_bytes(self.tail_bytes as u64),
            format_bytes(self.total_bytes as u64),
            format_bytes(hidden as u64),
        ))
    }

    /// Returns a note when hidden characters are shown as chips.
    #[must_use]
    pub(crate) fn revealed_label(&self) -> Option<String> {
        revealed_chars_label(self.revealed_chars)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutputFingerprint {
    len: usize,
    edge_hash: u64,
}

impl OutputFingerprint {
    /// Computes an O(1) fingerprint from length plus head and tail byte slices.
    #[must_use]
    fn compute(content: &str) -> Self {
        let bytes = content.as_bytes();
        let len = bytes.len();
        let mut hasher = DefaultHasher::new();
        len.hash(&mut hasher);
        let head_len = len.min(FINGERPRINT_EDGE_BYTES);
        bytes[..head_len].hash(&mut hasher);
        if len > FINGERPRINT_EDGE_BYTES {
            let tail_start = len.saturating_sub(FINGERPRINT_EDGE_BYTES);
            bytes[tail_start..].hash(&mut hasher);
        }
        Self {
            len,
            edge_hash: hasher.finish(),
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    id: ToolCallId,
    fingerprint: OutputFingerprint,
    preview: ToolOutputPreview,
}

/// Bounded UI-thread cache of capped tool-output previews.
#[derive(Debug, Default)]
pub(crate) struct ToolOutputPreviewCache {
    entries: Vec<CacheEntry>,
}

impl ToolOutputPreviewCache {
    const CAP: usize = 32;

    /// Returns a cached preview when the tool call id and fingerprint match.
    #[must_use]
    fn get(&self, id: ToolCallId, fingerprint: OutputFingerprint) -> Option<&ToolOutputPreview> {
        self.entries.iter().rev().find_map(|entry| {
            (entry.id == id && entry.fingerprint == fingerprint).then_some(&entry.preview)
        })
    }

    /// Inserts `preview`, evicting the oldest entry past [`Self::CAP`].
    fn insert(
        &mut self,
        id: ToolCallId,
        fingerprint: OutputFingerprint,
        preview: ToolOutputPreview,
    ) {
        self.entries.retain(|entry| entry.id != id);
        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(CacheEntry {
            id,
            fingerprint,
            preview,
        });
    }

    /// Drops all cached tool-output previews (called on conversation switch).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }

    /// Number of cached previews currently stored.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Builds a capped preview of `content` in which nothing is hidden or reordered.
///
/// The cap holds for the text to show. A chip is longer than the character it stands
/// for, so an output full of them is cut earlier.
#[must_use]
pub(crate) fn build_preview(content: &str) -> ToolOutputPreview {
    let total_bytes = content.len();
    if total_bytes <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES {
        let (text, revealed_chars) = readable(content);
        if text.len() <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES {
            return ToolOutputPreview {
                differs_from_output: text != content,
                text: SharedString::from(text),
                total_bytes,
                head_bytes: total_bytes,
                tail_bytes: 0,
                revealed_chars,
                truncated: false,
            };
        }
    }

    let (head, tail) = head_and_tail(
        content,
        (MAX_EXPANDED_OUTPUT_PREVIEW_BYTES - OMISSION_MARKER_BYTES) / 2,
    );
    let (mut text, revealed_in_head) = readable(head);
    let (tail_text, revealed_in_tail) = readable(tail);
    let omitted = total_bytes - head.len() - tail.len();
    text.push_str(&format!("\n… {omitted} bytes omitted …\n{tail_text}"));
    ToolOutputPreview {
        text: SharedString::from(text),
        total_bytes,
        head_bytes: head.len(),
        tail_bytes: tail.len(),
        revealed_chars: revealed_in_head + revealed_in_tail,
        differs_from_output: true,
        truncated: true,
    }
}

/// Returns the text to show for a part of the output, and how many hidden
/// characters it shows as chips.
fn readable(part: &str) -> (String, usize) {
    reveal_hidden_chars(&strip_terminal_codes(part))
}

/// Returns the longest length up to `max_bytes` for which the part that `part_of` gives
/// takes up at most `max_bytes` once it is readable.
fn fitting_len<'a>(max_bytes: usize, part_of: impl Fn(usize) -> &'a str) -> usize {
    let (mut fits, mut too_long) = (0, max_bytes + 1);
    while too_long - fits > 1 {
        let middle = usize::midpoint(fits, too_long);
        if readable(part_of(middle)).0.len() <= max_bytes {
            fits = middle;
        } else {
            too_long = middle;
        }
    }
    fits
}

/// Splits off a first and a last part of `content`, each at most `max_bytes` long as it
/// is shown. Either part is a little shorter when
/// that ends it at a line break, so that no terminal code or joined character is cut in
/// two.
fn head_and_tail(content: &str, max_bytes: usize) -> (&str, &str) {
    let middle = content.floor_char_boundary(content.len() / 2);
    let (first_half, second_half) = content.split_at(middle);
    let head_of = |len: usize| &first_half[..first_half.floor_char_boundary(len)];
    let tail_of = |len: usize| {
        &second_half[second_half.ceil_char_boundary(second_half.len().saturating_sub(len))..]
    };
    let head = head_of(fitting_len(max_bytes, head_of));
    let head = match head.rfind('\n') {
        Some(at) if head.len() - at <= MAX_CUT_SHIFT_BYTES => &head[..at],
        _ => head,
    };
    let tail = tail_of(fitting_len(max_bytes, tail_of));
    let tail = match tail.find('\n') {
        // A break at the very end would leave nothing to show.
        Some(at) if at < MAX_CUT_SHIFT_BYTES && at + 1 < tail.len() => &tail[at + 1..],
        _ => tail,
    };
    (head, tail)
}

/// Returns a cached [`ToolOutputPreview`], computing and inserting it on a miss.
///
/// On a cache hit, cloning [`ToolOutputPreview`] only bumps the `Arc` refcount
/// inside [`SharedString`] — zero bytes of tool output are copied.
pub(crate) fn cached_preview(
    cache: &RefCell<ToolOutputPreviewCache>,
    id: ToolCallId,
    content: &str,
) -> ToolOutputPreview {
    let fingerprint = OutputFingerprint::compute(content);
    if let Ok(cache) = cache.try_borrow()
        && let Some(hit) = cache.get(id, fingerprint)
    {
        return hit.clone();
    }
    let preview = build_preview(content);
    if let Ok(mut cache) = cache.try_borrow_mut() {
        cache.insert(id, fingerprint, preview.clone());
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_hit_reuses_shared_string_without_copying() {
        let cache = RefCell::new(ToolOutputPreviewCache::default());
        let id = ToolCallId::new();
        let payload = "line of output\n".repeat(4_000); // ~60 KiB

        let first = cached_preview(&cache, id, &payload);
        let second = cached_preview(&cache, id, &payload);

        assert!(first.truncated);
        assert!(first.head_bytes + first.tail_bytes <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES);
        assert_eq!(first.total_bytes, payload.len());
        assert!(first.truncation_label().is_some());
        // SharedString wraps Arc<str>: identical pointer proves zero copy on cache hit.
        assert_eq!(first.text.as_ptr(), second.text.as_ptr());
        assert_eq!(cache.borrow().len(), 1);
    }

    #[test]
    fn truncates_multibyte_utf8_cleanly() {
        let payload = "🚀日本語€".repeat(3_000);
        assert!(payload.len() > MAX_EXPANDED_OUTPUT_PREVIEW_BYTES);
        let preview = build_preview(&payload);
        assert!(preview.truncated);
        assert!(preview.head_bytes + preview.tail_bytes <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES);
        let (head, rest) = preview.text.split_once("\n… ").unwrap();
        let (_, tail) = rest.split_once(" bytes omitted …\n").unwrap();
        assert_eq!(
            (head.len(), tail.len()),
            (preview.head_bytes, preview.tail_bytes)
        );
        assert!(payload.starts_with(head) && payload.ends_with(tail));
    }

    #[test]
    fn hidden_characters_are_shown_and_color_codes_are_not() {
        let preview = build_preview("done\u{202E}txt.exe\n\u{1B}[31mERROR\u{1B}[0m\u{200B}");
        assert_eq!(preview.text.as_ref(), "done⟨U+202E⟩txt.exe\nERROR⟨U+200B⟩");
        assert_eq!(preview.revealed_chars, 2);
        assert!(preview.differs_from_output);
        assert!(preview.revealed_label().unwrap().starts_with("2 hidden"));

        let ordinary = "می\u{200C}خواهم 👩\u{200D}💻 שלום\n\tok";
        let preview = build_preview(ordinary);
        assert_eq!(preview.text.as_ref(), ordinary);
        assert!(preview.revealed_label().is_none());
    }

    #[test]
    fn long_output_keeps_its_end() {
        let payload = format!(
            "start\n{}\u{1B}[31mfailed\u{1B}[0m\u{202E}\nexit 1",
            "filler line\n".repeat(2_000)
        );
        let preview = build_preview(&payload);
        assert!(preview.text.starts_with("start\nfiller line\n"));
        assert!(preview.text.ends_with("\nfailed⟨U+202E⟩\nexit 1"));
        let hidden = payload.len() - preview.head_bytes - preview.tail_bytes;
        assert!(
            preview
                .text
                .contains(&format!("\n… {hidden} bytes omitted …\nfiller line\n"))
        );
        let label = preview.truncation_label().unwrap();
        assert!(label.contains("and last"), "{label}");
    }

    #[test]
    fn chips_do_not_make_the_shown_text_longer_than_the_cap() {
        let limit = MAX_EXPANDED_OUTPUT_PREVIEW_BYTES;
        for payload in [
            "\0".repeat(limit),
            "\0".repeat(limit / 4),
            format!("{}{}", "a".repeat(limit / 2), "\u{202E}".repeat(limit)),
        ] {
            let preview = build_preview(&payload);
            assert!(preview.text.len() <= limit, "{}", preview.text.len());
            assert!(
                preview.text.len() > limit - 512,
                "the space is used: {}",
                preview.text.len()
            );
            assert!(preview.truncated && preview.differs_from_output);
            assert!(preview.head_bytes > 0 && preview.tail_bytes > 0);
            let omitted = payload.len() - preview.head_bytes - preview.tail_bytes;
            assert!(preview.text.contains(&format!("{omitted} bytes omitted")));
        }
    }

    #[test]
    fn small_output_is_not_truncated() {
        let preview = build_preview("ok\n");
        assert!(!preview.truncated);
        assert_eq!(preview.text.as_ref(), "ok\n");
        assert_eq!((preview.head_bytes, preview.tail_bytes), (3, 0));
        assert!(!preview.differs_from_output);
        assert_eq!(preview.total_bytes, 3);
        assert!(preview.truncation_label().is_none());
    }

    #[test]
    fn cache_invalidates_on_change_and_enforces_cap() {
        let cache = RefCell::new(ToolOutputPreviewCache::default());
        let id = ToolCallId::new();
        let p1 = cached_preview(&cache, id, "first output");
        let p2 = cached_preview(&cache, id, "second output");
        assert_ne!(p1.text, p2.text);
        assert_eq!(p2.text.as_ref(), "second output");
        assert_eq!(cache.borrow().len(), 1);

        for i in 0..48 {
            let other = ToolCallId::new();
            let _ = cached_preview(&cache, other, &format!("payload-{i}"));
        }
        assert_eq!(cache.borrow().len(), ToolOutputPreviewCache::CAP);
    }
}
