//! Cached, bounded preview of MCP tool-call outputs for thread rendering.
//!
//! Tool outputs can be up to hundreds of kilobytes. Rendering a collapsed tool
//! card must never touch or clone `output.content`, and an expanded card must
//! neither clone the full payload on every frame nor push hundreds of kilobytes
//! into GPUI's text layout engine.
//!
//! This module caches UTF-8-safe capped [`SharedString`] (`Arc<str>`-backed)
//! previews keyed by `(ToolCallId, O(1) content fingerprint)` so repeated
//! frames perform only an atomic refcount bump.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui_kit::SharedString;
use shale_core::ToolCallId;

use crate::theme::format_bytes;

/// Hard cap on UTF-8 bytes rendered inside an expanded tool-output box.
///
/// Larger outputs remain intact in memory/storage and can be copied in full via
/// the card's copy action.
pub const MAX_EXPANDED_OUTPUT_PREVIEW_BYTES: usize = 16 * 1024;

/// Bytes sampled from the start and end of `content` for the O(1) fingerprint.
const FINGERPRINT_EDGE_BYTES: usize = 128;

/// Cached display preview of one tool call's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutputPreview {
    /// Capped UTF-8 preview text backed by `SharedString` (`Arc<str>`).
    pub text: SharedString,
    /// Full byte length of the underlying tool output.
    pub total_bytes: usize,
    /// Number of bytes from the underlying output included in `text`.
    pub shown_bytes: usize,
    /// `true` when `total_bytes > shown_bytes`.
    pub truncated: bool,
}

impl ToolOutputPreview {
    /// Returns a human-readable notice when the expanded output was capped.
    #[must_use]
    pub(crate) fn truncation_label(&self) -> Option<String> {
        if !self.truncated {
            return None;
        }
        let hidden = self.total_bytes.saturating_sub(self.shown_bytes);
        Some(format!(
            "Showing first {} of {} ({} hidden)",
            format_bytes(self.shown_bytes as u64),
            format_bytes(self.total_bytes as u64),
            format_bytes(hidden as u64),
        ))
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

/// Builds a UTF-8-safe capped preview for `content`.
#[must_use]
pub(crate) fn build_preview(content: &str) -> ToolOutputPreview {
    let total_bytes = content.len();
    if total_bytes <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES {
        return ToolOutputPreview {
            text: SharedString::from(content.to_owned()),
            total_bytes,
            shown_bytes: total_bytes,
            truncated: false,
        };
    }

    let mut cut = MAX_EXPANDED_OUTPUT_PREVIEW_BYTES.min(total_bytes);
    while cut > 0 && !content.is_char_boundary(cut) {
        cut -= 1;
    }
    ToolOutputPreview {
        text: SharedString::from(content[..cut].to_owned()),
        total_bytes,
        shown_bytes: cut,
        truncated: true,
    }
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
        assert!(first.shown_bytes <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES);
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
        assert!(preview.text.len() <= MAX_EXPANDED_OUTPUT_PREVIEW_BYTES);
        assert_eq!(preview.shown_bytes, preview.text.len());
        assert!(payload.starts_with(preview.text.as_ref()));
    }

    #[test]
    fn small_output_is_not_truncated() {
        let preview = build_preview("ok\n");
        assert!(!preview.truncated);
        assert_eq!(preview.text.as_ref(), "ok\n");
        assert_eq!(preview.shown_bytes, 3);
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
