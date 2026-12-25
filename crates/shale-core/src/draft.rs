//! Text and attachments a user has written but not sent yet.

use serde::{Deserialize, Serialize};

use crate::ids::{ConversationId, WindowId};
use crate::tree::Attachment;

/// The composer a file was chosen for: the window, and the chat it showed at that moment.
///
/// Reading a file takes time, and the window may show another chat when it is ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerTarget {
    pub window_id: WindowId,
    /// `None` stands for the composer while no chat is open.
    pub conversation_id: Option<ConversationId>,
}

/// Unsent composer contents of one chat.
///
/// Holds only what the user wrote or attached. Provider, model, and credentials are looked up
/// when the message is sent, so none of them can end up in a stored draft.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentDraft {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

impl UnsentDraft {
    /// Returns `true` when there is nothing worth keeping.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }

    /// Joins this draft with one written after it, so that neither is lost.
    ///
    /// The later text goes below this one. Text and attachments that both drafts contain appear
    /// once, for example when the user brought a sent message back with Undo and the same message
    /// is then returned because it could not be saved.
    #[must_use]
    pub fn followed_by(mut self, later: Self) -> Self {
        let later_is_below = format!("\n\n{}", later.text);
        if self.text.trim().is_empty() || later.text.starts_with(&self.text) {
            self.text = later.text;
        } else if !later.text.trim().is_empty() && !self.text.ends_with(&later_is_below) {
            self.text.push_str(&later_is_below);
        }
        for attachment in later.attachments {
            if self.attachments.iter().all(|a| a.id != attachment.id) {
                self.attachments.push(attachment);
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::AttachmentId;
    use crate::tree::AttachmentKind;

    fn text(text: &str) -> UnsentDraft {
        UnsentDraft {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    #[test]
    fn joining_keeps_both_texts_and_repeats_neither() {
        let join = |a: &str, b: &str| text(a).followed_by(text(b)).text;
        assert_eq!(join("first", "second"), "first\n\nsecond");
        assert_eq!(join("", "second"), "second");
        assert_eq!(join("first", ""), "first");
        assert_eq!(join("same", "same"), "same");
        assert_eq!(join("same", "same, continued"), "same, continued");
        assert_eq!(join("first\n\nsecond", "second"), "first\n\nsecond");
    }

    #[test]
    fn joining_keeps_every_attachment_once() {
        let attachment = |name: &str| Attachment {
            id: AttachmentId::new(),
            name: name.into(),
            mime_type: "text/plain".into(),
            kind: AttachmentKind::TextSnippet,
            size_bytes: 1,
            path: None,
            data_base64: Some("YQ==".into()),
            blob_sha256: None,
        };
        let (a, b) = (attachment("a"), attachment("b"));
        let earlier = UnsentDraft {
            text: String::new(),
            attachments: vec![a.clone()],
        };
        let later = UnsentDraft {
            text: String::new(),
            attachments: vec![a.clone(), b.clone()],
        };
        assert!(!earlier.is_empty());
        assert_eq!(earlier.followed_by(later).attachments, [a, b]);
    }
}
