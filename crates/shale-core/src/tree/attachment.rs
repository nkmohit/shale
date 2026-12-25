//! Files, pictures and pages attached to a message.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::AttachmentId;
use crate::outside_text::TextOrigin;

/// Kind of attachment associated with a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
    TextSnippet,
}

/// [`Attachment::path`] of content that an MCP server supplied. The server's name is
/// in the attachment's name.
pub const MCP_ATTACHMENT_PATH: &str = "mcp:";

/// File, image, or text snippet attached to a message.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: AttachmentId,
    pub name: String,
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub size_bytes: u64,
    /// Where the content came from: the scheme and host of a web page,
    /// [`MCP_ATTACHMENT_PATH`], or a path relative to a knowledge folder.
    /// Conversations saved by older versions can
    /// still contain an absolute local path or a full URL, so use
    /// [`Attachment::redacted_path`] for anything that leaves the database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// SHA-256 hex digest of raw bytes stored in the local `attachment_blobs` table.
    ///
    /// Set when a message is loaded lazily without hydrating `data_base64`. Never
    /// sent across export, import, or sync boundaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
}

/// Most pixels a generated image may have, in any shape. The largest size sold today, 8K,
/// is just below it.
///
/// A file of a few hundred kilobytes can declare gigabytes of pixels, so this is checked
/// against the size in the file header before anything is decoded.
pub const MAX_IMAGE_PIXELS: u64 = 8192 * 8192;

/// Counts the image attachments in `attachments`.
pub(crate) fn count_images(attachments: &[Attachment]) -> u64 {
    attachments
        .iter()
        .filter(|att| att.kind == AttachmentKind::Image)
        .count() as u64
}

impl Attachment {
    /// Returns `true` for an image whose data is stored (inline or as a content-addressed blob),
    /// so that it can be sent to a model.
    ///
    /// Imported chats keep image attachments without data. No provider ever receives those.
    #[must_use]
    pub fn has_image_data(&self) -> bool {
        self.kind == AttachmentKind::Image
            && (self
                .data_base64
                .as_deref()
                .is_some_and(|data| !data.trim().is_empty())
                || self
                    .blob_sha256
                    .as_deref()
                    .is_some_and(|sha| !sha.trim().is_empty()))
    }

    /// Returns `true` when this attachment represents a PDF document (`application/pdf`).
    #[must_use]
    pub fn is_pdf(&self) -> bool {
        self.kind == AttachmentKind::File
            && self.mime_type.split(';').next().is_some_and(|mime| {
                mime.trim()
                    .eq_ignore_ascii_case(crate::request_limits::PDF_MIME_TYPE)
            })
    }

    /// Returns `true` for a PDF attachment whose raw bytes are stored (inline or as a blob).
    #[must_use]
    pub fn has_pdf_data(&self) -> bool {
        self.is_pdf()
            && (self
                .data_base64
                .as_deref()
                .is_some_and(|data| !data.trim().is_empty())
                || self
                    .blob_sha256
                    .as_deref()
                    .is_some_and(|sha| !sha.trim().is_empty()))
    }

    /// Returns the part of `path` that is safe to save or share.
    ///
    /// Only the scheme and host of a web URL are kept. Secret links often carry
    /// their secret in the path (`/private-<token>/basic.ics`), where it cannot
    /// be told apart from an ordinary word. Everything else is dropped, because
    /// local paths take many forms (`/home/...`, `C:\...`, `\\server\share`,
    /// `file://...`).
    #[must_use]
    pub fn redacted_path(&self) -> Option<String> {
        let path = self.path.as_deref()?;
        if path == MCP_ATTACHMENT_PATH {
            return Some(path.to_owned());
        }
        web_origin(path)
    }

    /// Where the content came from. A file that the user attached is the default.
    #[must_use]
    pub fn origin(&self) -> TextOrigin {
        match self.path.as_deref() {
            Some(MCP_ATTACHMENT_PATH) => TextOrigin::McpResource,
            Some(path) if web_origin(path).is_some() => TextOrigin::WebPage,
            _ => TextOrigin::File,
        }
    }

    /// Returns `name` without the URL path that the name of a web page contains.
    ///
    /// Names of other attachments are returned unchanged.
    #[must_use]
    pub fn redacted_name(&self) -> Cow<'_, str> {
        match self.name.split_once('/') {
            Some((host, _)) if self.origin() == TextOrigin::WebPage => {
                Cow::Owned(format!("{host}/\u{2026}"))
            }
            _ => Cow::Borrowed(&self.name),
        }
    }

    /// Whether [`Attachment::redact_source`] would leave this unchanged.
    #[must_use]
    pub fn is_source_redacted(&self) -> bool {
        self.path == self.redacted_path() && self.name == self.redacted_name()
    }

    /// Removes local paths and URL secrets from `path` and `name`.
    pub fn redact_source(&mut self) {
        // The name is recognised as a URL label by the path, so it goes first.
        self.name = self.redacted_name().into_owned();
        self.path = self.redacted_path();
    }
}

/// Returns `scheme://host[:port]` of an `http(s)` URL, or `None` for anything else.
///
/// This is the part of a web address that is safe to save, share or show in an
/// error. The user info, path, query and fragment can each hold a secret.
#[must_use]
pub fn web_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

impl fmt::Debug for Attachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let data_summary = self
            .data_base64
            .as_ref()
            .map(|s| format!("<base64 {} bytes>", s.len()));
        f.debug_struct("Attachment")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("mime_type", &self.mime_type)
            .field("kind", &self.kind)
            .field("size_bytes", &self.size_bytes)
            .field("path", &self.path)
            .field("data_base64", &data_summary)
            .field("blob_sha256", &self.blob_sha256)
            .finish()
    }
}
