//! Attachment metadata shared by the Open WebUI, Cherry Studio, and Chatbox parsers.
//!
//! Only names, types, and sizes are imported. File contents are left out, as in the
//! ChatGPT and Claude importers, and the import report says so.

use std::borrow::Cow;

use serde_json::{Map, Value};
use shale_core::{Attachment, AttachmentId, AttachmentKind};

use super::common::{derive_uuid, extract_str};

const MAX_ATTACHMENT_NAME_CHARS: usize = 255;
const UNKNOWN_MIME: &str = "application/octet-stream";

/// Separates image and file parts from the text parts of structured message content.
pub(super) fn split_media_parts(content: Option<&Value>) -> (Option<Cow<'_, Value>>, Vec<&Value>) {
    let Some(value) = content else {
        return (None, Vec::new());
    };
    let Some(parts) = value.as_array() else {
        return (Some(Cow::Borrowed(value)), Vec::new());
    };
    let (media, text): (Vec<&Value>, Vec<&Value>) =
        parts.iter().partition(|part| is_media_part(part));
    if media.is_empty() {
        return (Some(Cow::Borrowed(value)), media);
    }
    let text = Value::Array(text.into_iter().cloned().collect());
    (Some(Cow::Owned(text)), media)
}

/// Whether a content part or message block is an image or file rather than text.
pub(super) fn is_media_part(part: &Value) -> bool {
    part.get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| {
            ["image", "image_url", "file"]
                .iter()
                .any(|media| kind.eq_ignore_ascii_case(media))
        })
}

/// Elements of the array fields named by `keys`, such as `files`.
pub(super) fn listed_media<'a>(message: &'a Map<String, Value>, keys: &[&str]) -> Vec<&'a Value> {
    keys.iter()
        .filter_map(|key| message.get(*key).and_then(Value::as_array))
        .flatten()
        .collect()
}

/// Maps exported image and file records to metadata-only attachments.
///
/// `message_key` identifies the message, so repeated imports derive the same IDs.
pub(super) fn media_attachments(
    namespace: &str,
    message_key: &str,
    media: &[&Value],
) -> Vec<Attachment> {
    media
        .iter()
        .enumerate()
        .filter_map(|(index, value)| {
            let details = describe_media(value)?;
            Some(Attachment {
                id: AttachmentId::from_uuid(derive_uuid(
                    &format!("{namespace}-attachment"),
                    message_key,
                    &format!("{index}:{}", details.name),
                )),
                name: details.name,
                mime_type: details.mime_type,
                kind: details.kind,
                size_bytes: details.size_bytes,
                path: None,
                data_base64: None,
                blob_sha256: None,
            })
        })
        .collect()
}

/// Gives a message that consists only of attachments a visible body.
///
/// Messages with empty content are dropped when the conversation tree is built.
pub(super) fn placeholder_if_empty(content: String, attachments: &[Attachment]) -> String {
    if !content.trim().is_empty() || attachments.is_empty() {
        return content;
    }
    let lines: Vec<&str> = attachments
        .iter()
        .map(|attachment| match attachment.kind {
            AttachmentKind::Image => "*[image omitted]*",
            AttachmentKind::File | AttachmentKind::TextSnippet => "*[file omitted]*",
        })
        .collect();
    lines.join("\n")
}

struct MediaDetails {
    name: String,
    mime_type: String,
    kind: AttachmentKind,
    size_bytes: u64,
}

fn describe_media(value: &Value) -> Option<MediaDetails> {
    // Some exports list images as bare data URLs instead of objects.
    if let Some(url) = value.as_str() {
        let (mime_type, size_bytes) = parse_data_url(url)?;
        return Some(finish_details(None, Some(mime_type), size_bytes, true));
    }

    let record = value.as_object()?;
    let file = record.get("file").and_then(Value::as_object);
    let file_meta = file.and_then(|f| f.get("meta")).and_then(Value::as_object);
    // Most specific record first: `file.meta`, then `file`, then the entry itself.
    let sources = || [file_meta, file, Some(record)].into_iter().flatten();

    let data_url = record
        .get("url")
        .or_else(|| record.get("image_url").and_then(|v| v.get("url")))
        .or_else(|| record.get("image_url"))
        .and_then(Value::as_str)
        .and_then(parse_data_url);
    let name = sources().find_map(|s| {
        extract_str(
            s,
            &["origin_name", "name", "filename", "file_name", "fileName"],
        )
    });
    let mime_type = sources()
        .find_map(|s| {
            extract_str(
                s,
                &["content_type", "mime_type", "mimeType", "fileType", "type"],
            )
            .filter(|mime| mime.contains('/'))
        })
        .or_else(|| data_url.as_ref().map(|(mime, _)| mime.clone()));
    let size_bytes = sources()
        .find_map(|s| {
            s.get("size")
                .or_else(|| s.get("file_size"))
                .and_then(Value::as_u64)
        })
        .or_else(|| data_url.as_ref().map(|(_, size)| *size))
        .unwrap_or(0);
    let is_image = record
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("image"));
    Some(finish_details(name, mime_type, size_bytes, is_image))
}

fn finish_details(
    name: Option<String>,
    mime_type: Option<String>,
    size_bytes: u64,
    declared_image: bool,
) -> MediaDetails {
    let name = name.as_deref().and_then(clean_name);
    let mime_type = mime_type
        .or_else(|| name.as_deref().and_then(mime_from_name).map(str::to_owned))
        .unwrap_or_else(|| UNKNOWN_MIME.to_owned());
    let kind = if declared_image || mime_type.starts_with("image/") {
        AttachmentKind::Image
    } else {
        AttachmentKind::File
    };
    let fallback_name = match kind {
        AttachmentKind::Image => "image",
        AttachmentKind::File | AttachmentKind::TextSnippet => "attachment",
    };
    MediaDetails {
        name: name.unwrap_or_else(|| fallback_name.to_owned()),
        mime_type,
        kind,
        size_bytes,
    }
}

/// Reduces an exported name to a bounded file name without directories.
fn clean_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_ATTACHMENT_NAME_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Reads the MIME type and decoded size of a base64 `data:` URL without decoding it.
fn parse_data_url(url: &str) -> Option<(String, u64)> {
    let (header, payload) = url.strip_prefix("data:")?.split_once(',')?;
    let mime = header.strip_suffix(";base64")?.split(';').next()?.trim();
    let mime = if mime.contains('/') {
        mime
    } else {
        UNKNOWN_MIME
    };
    let digits = payload.trim_end().trim_end_matches('=').len() as u64;
    Some((mime.to_ascii_lowercase(), digits * 3 / 4))
}

fn mime_from_name(name: &str) -> Option<&'static str> {
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        _ => return None,
    })
}
