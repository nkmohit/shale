//! Short previews of attachments and their cache.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use gpui_kit::SharedString;

use shale_core::{Attachment, AttachmentId, AttachmentKind, decode_base64_utf8};

use crate::theme::format_bytes;

/// Maximum number of decoded composer attachment preview snippets kept in cache.
const ATTACHMENT_PREVIEW_CACHE_CAP: usize = 32;
/// Base64 payloads up to this byte length are hashed in full; larger payloads use an O(1)
/// length + head/mid/tail fingerprint whose head slice still covers the full 4-line / 280-char
/// preview prefix.
const ATTACHMENT_PREVIEW_FULL_HASH_BYTES: usize = 2048;
const ATTACHMENT_PREVIEW_HEAD_HASH_BYTES: usize = 1536;
const ATTACHMENT_PREVIEW_SAMPLE_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AttachmentPreviewFingerprint {
    data_len: Option<usize>,
    hash: u64,
}

impl AttachmentPreviewFingerprint {
    #[must_use]
    pub(crate) fn compute(att: &Attachment) -> Self {
        let mut hasher = DefaultHasher::new();
        std::mem::discriminant(&att.kind).hash(&mut hasher);
        att.name.hash(&mut hasher);
        att.mime_type.hash(&mut hasher);
        att.size_bytes.hash(&mut hasher);
        att.blob_sha256.hash(&mut hasher);
        let data_len = att.data_base64.as_deref().map(|raw| {
            let bytes = raw.as_bytes();
            let len = bytes.len();
            len.hash(&mut hasher);
            if len <= ATTACHMENT_PREVIEW_FULL_HASH_BYTES {
                bytes.hash(&mut hasher);
            } else {
                bytes[..ATTACHMENT_PREVIEW_HEAD_HASH_BYTES].hash(&mut hasher);
                let mid_start = (len / 2).saturating_sub(ATTACHMENT_PREVIEW_SAMPLE_BYTES / 2);
                let mid_end = (mid_start + ATTACHMENT_PREVIEW_SAMPLE_BYTES).min(len);
                bytes[mid_start..mid_end].hash(&mut hasher);
                let tail_start = len.saturating_sub(ATTACHMENT_PREVIEW_SAMPLE_BYTES);
                bytes[tail_start..].hash(&mut hasher);
            }
            len
        });
        Self {
            data_len,
            hash: hasher.finish(),
        }
    }
}

#[derive(Debug)]
struct AttachmentPreviewCacheEntry {
    pub(super) id: AttachmentId,
    fingerprint: AttachmentPreviewFingerprint,
    preview: SharedString,
}

/// Bounded UI-thread cache of decoded composer attachment preview snippets (`SharedString`).
///
/// Keyed by `(AttachmentId, fingerprint)` so expanding an attachment preview chip
/// performs zero `decode_base64_utf8` calls on subsequent keystrokes and paint frames.
#[derive(Debug, Default)]
pub(crate) struct ComposerAttachmentPreviewCache {
    entries: Vec<AttachmentPreviewCacheEntry>,
    computations: u64,
}

impl ComposerAttachmentPreviewCache {
    pub(crate) const CAP: usize = ATTACHMENT_PREVIEW_CACHE_CAP;

    /// Returns a cached preview snippet if already computed for `(id, fingerprint)`.
    #[must_use]
    pub(crate) fn peek(
        &self,
        id: AttachmentId,
        fingerprint: AttachmentPreviewFingerprint,
    ) -> Option<SharedString> {
        self.entries
            .iter()
            .rposition(|entry| entry.id == id && entry.fingerprint == fingerprint)
            .map(|pos| self.entries[pos].preview.clone())
    }

    /// Inserts a precomputed preview snippet under `(id, fingerprint)`.
    pub(crate) fn insert_with_fingerprint(
        &mut self,
        id: AttachmentId,
        fingerprint: AttachmentPreviewFingerprint,
        preview: SharedString,
    ) {
        self.entries.retain(|entry| entry.id != id);
        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(AttachmentPreviewCacheEntry {
            id,
            fingerprint,
            preview,
        });
    }

    /// Returns a cached preview snippet or decodes and caches it on a miss.
    #[must_use]
    pub(crate) fn get_or_compute(&mut self, att: &Attachment) -> SharedString {
        let fingerprint = AttachmentPreviewFingerprint::compute(att);
        if let Some(pos) = self
            .entries
            .iter()
            .rposition(|entry| entry.id == att.id && entry.fingerprint == fingerprint)
        {
            let last = self.entries.len() - 1;
            if pos != last {
                let entry = self.entries.remove(pos);
                self.entries.push(entry);
            }
            return self.entries[last].preview.clone();
        }

        let preview = build_attachment_preview_body(att);
        self.computations = self.computations.saturating_add(1);
        self.insert_with_fingerprint(att.id, fingerprint, preview.clone());
        preview
    }

    pub(crate) fn remove(&mut self, id: AttachmentId) {
        self.entries.retain(|entry| entry.id != id);
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn computations(&self) -> u64 {
        self.computations
    }
}

/// Formats the 4-line / 280-char decoded text snippet preview for a non-image attachment.
#[must_use]
pub(crate) fn format_text_preview_body(
    name: &str,
    size_bytes: u64,
    data_base64: Option<&str>,
) -> SharedString {
    let body = data_base64
        .and_then(decode_base64_utf8)
        .map(|text| {
            let snippet: String = text.lines().take(4).collect::<Vec<_>>().join("\n");
            if snippet.chars().count() > 280 {
                let head: String = snippet.chars().take(279).collect();
                format!("{head}…")
            } else {
                snippet
            }
        })
        .unwrap_or_else(|| format!("{name} ({})", format_bytes(size_bytes)));
    SharedString::from(body)
}

/// Builds the 4-line / 280-char decoded preview body for a composer attachment.
#[must_use]
fn build_attachment_preview_body(att: &Attachment) -> SharedString {
    match att.kind {
        AttachmentKind::Image => SharedString::from(format!(
            "Image attachment ({}) · {}",
            att.mime_type,
            format_bytes(att.size_bytes),
        )),
        AttachmentKind::File if att.is_pdf() => SharedString::from(format!(
            "PDF document ({}) · {}",
            att.mime_type,
            format_bytes(att.size_bytes),
        )),
        AttachmentKind::File | AttachmentKind::TextSnippet => {
            format_text_preview_body(&att.name, att.size_bytes, att.data_base64.as_deref())
        }
    }
}

/// Returns a cached attachment preview snippet backed by `cache` (O(1) refcount clone on hit).
#[must_use]
pub(crate) fn cached_attachment_preview_body(
    cache: &RefCell<ComposerAttachmentPreviewCache>,
    att: &Attachment,
) -> SharedString {
    if let Ok(mut cache) = cache.try_borrow_mut() {
        return cache.get_or_compute(att);
    }
    build_attachment_preview_body(att)
}
