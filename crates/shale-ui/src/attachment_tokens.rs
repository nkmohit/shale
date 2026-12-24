//! Cached token estimates for the attachments staged in the composer.
//!
//! Estimating a text attachment decodes up to 512 KiB of base64 and scans the decoded text,
//! which takes about 2 ms. The composer and the Inspector both show the result, so it is
//! computed once per attachment instead of on every frame.

use std::collections::HashMap;

use shale_core::{Attachment, AttachmentId, AttachmentKind, estimate_attachment_tokens};

/// Everything [`estimate_attachment_tokens`] reads from an [`Attachment`].
///
/// The payload is identified by the address and length of its buffer, not by its bytes, because
/// reading them on every frame is the cost this cache avoids. Replacing the payload allocates a
/// new buffer, and staged attachments are never written to in place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentVersion {
    kind: AttachmentKind,
    name: String,
    mime_type: String,
    size_bytes: u64,
    data: Option<(usize, usize)>,
}

impl AttachmentVersion {
    fn data_identity(attachment: &Attachment) -> Option<(usize, usize)> {
        attachment
            .data_base64
            .as_deref()
            .map(|data| (data.as_ptr() as usize, data.len()))
    }

    fn of(attachment: &Attachment) -> Self {
        Self {
            kind: attachment.kind,
            name: attachment.name.clone(),
            mime_type: attachment.mime_type.clone(),
            size_bytes: attachment.size_bytes,
            data: Self::data_identity(attachment),
        }
    }

    fn matches(&self, attachment: &Attachment) -> bool {
        self.kind == attachment.kind
            && self.name == attachment.name
            && self.mime_type == attachment.mime_type
            && self.size_bytes == attachment.size_bytes
            && self.data == Self::data_identity(attachment)
    }
}

/// Token estimates of the staged attachments, keyed by attachment and version.
#[derive(Debug, Clone, Default)]
pub(crate) struct AttachmentTokenCache {
    entries: HashMap<AttachmentId, (AttachmentVersion, usize)>,
    computations: u64,
    #[cfg(test)]
    lookups: u64,
}

impl AttachmentTokenCache {
    /// Returns the estimate for `attachment`, computing it when it is new or was changed.
    pub(crate) fn tokens(&mut self, attachment: &Attachment) -> usize {
        #[cfg(test)]
        {
            self.lookups += 1;
        }
        if let Some((version, tokens)) = self.entries.get(&attachment.id)
            && version.matches(attachment)
        {
            return *tokens;
        }
        let tokens = estimate_attachment_tokens(attachment);
        self.computations = self.computations.saturating_add(1);
        self.entries
            .insert(attachment.id, (AttachmentVersion::of(attachment), tokens));
        tokens
    }

    /// Sums the estimates of all `staged` attachments and forgets those no longer staged.
    pub(crate) fn total(&mut self, staged: &[Attachment]) -> usize {
        let total = staged.iter().fold(0usize, |total, attachment| {
            total.saturating_add(self.tokens(attachment))
        });
        if self.entries.len() > staged.len() {
            self.entries
                .retain(|id, _| staged.iter().any(|attachment| attachment.id == *id));
        }
        total
    }

    /// Number of times an attachment was decoded and counted.
    #[cfg(test)]
    pub(crate) fn computations(&self) -> u64 {
        self.computations
    }

    /// Number of times an estimate was asked for, whether or not it was already known.
    #[cfg(test)]
    pub(crate) fn lookups(&self) -> u64 {
        self.lookups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_attachment(name: &str, text: &str) -> Attachment {
        Attachment {
            id: AttachmentId::new(),
            name: name.into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::File,
            size_bytes: text.len() as u64,
            path: None,
            data_base64: Some(shale_core::encode_base64(text.as_bytes())),
        }
    }

    #[test]
    fn unchanged_attachments_are_counted_once() {
        let mut cache = AttachmentTokenCache::default();
        let staged = vec![
            text_attachment("a.log", &"large log line\n".repeat(30_000)),
            text_attachment("b.rs", "fn main() {}"),
        ];
        let expected: usize = staged.iter().map(estimate_attachment_tokens).sum();

        for _frame in 0..20 {
            assert_eq!(cache.total(&staged), expected);
            assert_eq!(
                cache.tokens(&staged[0]),
                estimate_attachment_tokens(&staged[0])
            );
        }
        assert_eq!(cache.computations(), 2);
    }

    #[test]
    fn changed_attachments_are_counted_again_and_removed_ones_forgotten() {
        let mut cache = AttachmentTokenCache::default();
        let mut staged = vec![
            text_attachment("a.txt", "aaaa aaaa"),
            text_attachment("b.txt", "one two three"),
        ];
        cache.total(&staged);

        // Same id and same length, but other text.
        staged[0].data_base64 = Some(shale_core::encode_base64(b"a,b,c,d,e"));
        let expected: usize = staged.iter().map(estimate_attachment_tokens).sum();
        assert_eq!(cache.total(&staged), expected);
        assert_eq!(cache.computations(), 3);

        staged[0].name = "a much longer file name.txt".into();
        let expected: usize = staged.iter().map(estimate_attachment_tokens).sum();
        assert_eq!(cache.total(&staged), expected);
        assert_eq!(cache.computations(), 4);

        staged.remove(0);
        assert_eq!(cache.total(&staged), estimate_attachment_tokens(&staged[0]));
        assert_eq!(cache.computations(), 4);
        assert_eq!(cache.entries.len(), 1);
    }
}
