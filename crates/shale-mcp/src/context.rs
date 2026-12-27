//! Parsing of MCP prompts, resources, resource templates, and completions.
//!
//! All input is untrusted: names and URIs are bounded, display text loses its
//! control and bidi characters, and entries that do not fit are skipped.

use serde_json::Value;
use shale_core::{
    McpPromptArgument, McpPromptSpec, McpResourceSpec, McpResourceTemplateSpec, clean_outside_text,
    uri_template_variables,
};

use crate::output::truncate_utf8;

/// Maximum byte length accepted for a prompt, argument, or resource name.
const MAX_NAME_BYTES: usize = 256;
/// Maximum byte length accepted for a resource URI or URI template.
pub const MAX_RESOURCE_URI_BYTES: usize = 2048;
/// Maximum byte length retained for a prompt or resource description.
const MAX_DESCRIPTION_BYTES: usize = 1024;
/// Maximum number of arguments accepted for a single prompt.
pub const MAX_PROMPT_ARGUMENTS: usize = 32;
/// Maximum number of messages kept from a `prompts/get` result.
pub const MAX_PROMPT_MESSAGES: usize = 64;
/// Maximum number of contents kept from a `resources/read` result.
pub const MAX_RESOURCE_CONTENTS: usize = 16;
/// Maximum number of dropped parts named one by one in a result.
const MAX_NAMED_DROPPED_PARTS: usize = 8;
/// Maximum byte length of the name given to a dropped part.
const MAX_DROPPED_LABEL_BYTES: usize = 120;
/// Maximum number of suggestions kept from a `completion/complete` result.
pub const MAX_COMPLETION_VALUES: usize = 100;

/// Role of one message returned by `prompts/get`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpPromptRole {
    User,
    Assistant,
}

/// Payload of a resource. Blobs stay base64-encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpResourceBody {
    Text(String),
    Blob(String),
}

/// One entry of a `resources/read` result or an embedded prompt resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpResourceContent {
    pub uri: String,
    pub mime_type: Option<String>,
    pub body: McpResourceBody,
}

/// Content of one prompt message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpPromptContent {
    Text(String),
    Image {
        mime_type: String,
        data_base64: String,
    },
    Resource(McpResourceContent),
    ResourceLink {
        uri: String,
    },
    /// A part Shale cannot use, identified by its declared type.
    Unsupported(String),
}

/// One message returned by `prompts/get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPromptMessage {
    pub role: McpPromptRole,
    pub content: McpPromptContent,
}

/// Usable parts of a server response, plus a description of every part left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpParts<T> {
    pub items: Vec<T>,
    /// One line per dropped part, for the first few of them.
    pub dropped: Vec<String>,
    /// Dropped parts that have no line in `dropped`.
    pub dropped_unnamed: usize,
}

/// Collects descriptions of dropped parts without letting a server flood them.
#[derive(Default)]
struct DroppedParts {
    named: Vec<String>,
    unnamed: usize,
}

impl DroppedParts {
    fn push(&mut self, name: impl FnOnce() -> String, reason: &str) {
        if self.named.len() < MAX_NAMED_DROPPED_PARTS {
            self.named.push(format!("Left out {}: {reason}", name()));
        } else {
            self.unnamed += 1;
        }
    }
}

/// Turns untrusted text into one short line without invisible, bidi, control,
/// or terminal escape sequences.
#[must_use]
pub fn single_line_label(text: &str, max_bytes: usize) -> String {
    let cleaned = clean_outside_text(text);
    let single_line = cleaned.replace(
        |c: char| is_hidden_control(c) || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    );
    truncate_utf8(single_line.trim(), max_bytes).replace('\n', " ")
}

/// Catalog entry with the key and size used for deduplication and byte caps.
pub(crate) struct CatalogEntry<T> {
    pub(crate) key: String,
    pub(crate) bytes: usize,
    pub(crate) item: T,
}

fn is_hidden_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

/// Returns an identifier only when it can be echoed back to the server as is.
fn identifier(raw: &Value, field: &str, max_bytes: usize) -> Option<String> {
    raw.get(field)
        .and_then(Value::as_str)
        .filter(|s| {
            !s.trim().is_empty() && s.len() <= max_bytes && !s.chars().any(is_hidden_control)
        })
        .map(str::to_owned)
}

/// Single-line text that is only ever displayed.
fn display_text(raw: &Value, field: &str, max_bytes: usize) -> Option<String> {
    let text = single_line_label(raw.get(field).and_then(Value::as_str)?, max_bytes);
    (!text.is_empty()).then_some(text)
}

fn text_bytes(parts: &[Option<&str>]) -> usize {
    parts.iter().flatten().map(|s| s.len()).sum()
}

pub(crate) fn parse_prompt(server_id: &str, raw: &Value) -> Option<CatalogEntry<McpPromptSpec>> {
    let name = identifier(raw, "name", MAX_NAME_BYTES)?;
    let raw_arguments = raw
        .get("arguments")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if raw_arguments.len() > MAX_PROMPT_ARGUMENTS {
        return None;
    }
    // A prompt with an unusable argument could never be filled in correctly.
    let arguments = raw_arguments
        .iter()
        .map(|arg| {
            Some(McpPromptArgument {
                name: identifier(arg, "name", MAX_NAME_BYTES)?,
                description: display_text(arg, "description", MAX_DESCRIPTION_BYTES)
                    .unwrap_or_default(),
                required: arg
                    .get("required")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let title = display_text(raw, "title", MAX_NAME_BYTES);
    let description = display_text(raw, "description", MAX_DESCRIPTION_BYTES).unwrap_or_default();
    let bytes = text_bytes(&[Some(&name), title.as_deref(), Some(&description)])
        + arguments
            .iter()
            .map(|a| a.name.len() + a.description.len())
            .sum::<usize>();
    Some(CatalogEntry {
        key: name.clone(),
        bytes,
        item: McpPromptSpec {
            server_id: server_id.to_owned(),
            name,
            title,
            description,
            arguments,
        },
    })
}

pub(crate) fn parse_resource(
    server_id: &str,
    raw: &Value,
) -> Option<CatalogEntry<McpResourceSpec>> {
    let uri = identifier(raw, "uri", MAX_RESOURCE_URI_BYTES)?;
    let name = display_text(raw, "name", MAX_NAME_BYTES).unwrap_or_else(|| uri.clone());
    let title = display_text(raw, "title", MAX_NAME_BYTES);
    let description = display_text(raw, "description", MAX_DESCRIPTION_BYTES).unwrap_or_default();
    let mime_type = display_text(raw, "mimeType", MAX_NAME_BYTES);
    Some(CatalogEntry {
        key: uri.clone(),
        bytes: text_bytes(&[
            Some(&uri),
            Some(&name),
            title.as_deref(),
            Some(&description),
            mime_type.as_deref(),
        ]),
        item: McpResourceSpec {
            server_id: server_id.to_owned(),
            uri,
            name,
            title,
            description,
            mime_type,
        },
    })
}

pub(crate) fn parse_resource_template(
    server_id: &str,
    raw: &Value,
) -> Option<CatalogEntry<McpResourceTemplateSpec>> {
    let uri_template = identifier(raw, "uriTemplate", MAX_RESOURCE_URI_BYTES)?;
    // Skip malformed templates and ones with too many fields for a form.
    uri_template_variables(&uri_template).filter(|vars| vars.len() <= MAX_PROMPT_ARGUMENTS)?;
    let name = display_text(raw, "name", MAX_NAME_BYTES).unwrap_or_else(|| uri_template.clone());
    let title = display_text(raw, "title", MAX_NAME_BYTES);
    let description = display_text(raw, "description", MAX_DESCRIPTION_BYTES).unwrap_or_default();
    let mime_type = display_text(raw, "mimeType", MAX_NAME_BYTES);
    Some(CatalogEntry {
        key: uri_template.clone(),
        bytes: text_bytes(&[
            Some(&uri_template),
            Some(&name),
            title.as_deref(),
            Some(&description),
            mime_type.as_deref(),
        ]),
        item: McpResourceTemplateSpec {
            server_id: server_id.to_owned(),
            uri_template,
            name,
            title,
            description,
            mime_type,
        },
    })
}

fn parse_resource_content(raw: &Value) -> Option<McpResourceContent> {
    let text_field = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
    let body = match text_field("text") {
        Some(text) => McpResourceBody::Text(text),
        None => McpResourceBody::Blob(text_field("blob")?),
    };
    Some(McpResourceContent {
        uri: text_field("uri").unwrap_or_default(),
        mime_type: text_field("mimeType"),
        body,
    })
}

fn parse_prompt_content(raw: &Value) -> McpPromptContent {
    let kind = raw.get("type").and_then(Value::as_str).unwrap_or("unknown");
    let text_field = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
    let parsed = match kind {
        "text" => text_field("text").map(McpPromptContent::Text),
        "image" => text_field("data").map(|data_base64| McpPromptContent::Image {
            mime_type: text_field("mimeType").unwrap_or_default(),
            data_base64,
        }),
        "resource" => raw
            .get("resource")
            .and_then(parse_resource_content)
            .map(McpPromptContent::Resource),
        "resource_link" => text_field("uri").map(|uri| McpPromptContent::ResourceLink { uri }),
        _ => None,
    };
    parsed.unwrap_or_else(|| McpPromptContent::Unsupported(single_line_label(kind, 64)))
}

/// Parses a `prompts/get` result, or returns `None` when it has no messages array.
pub(crate) fn parse_prompt_messages(result: &Value) -> Option<McpParts<McpPromptMessage>> {
    let messages = result.get("messages")?.as_array()?;
    let mut items = Vec::new();
    let mut dropped = DroppedParts::default();
    for (idx, raw) in messages.iter().enumerate() {
        let name = || format!("prompt message {}", idx + 1);
        let Some(content) = raw.get("content") else {
            dropped.push(name, "it has no content");
            continue;
        };
        if items.len() >= MAX_PROMPT_MESSAGES {
            dropped.push(
                name,
                &format!("only {MAX_PROMPT_MESSAGES} messages are accepted"),
            );
            continue;
        }
        let role = match raw.get("role").and_then(Value::as_str) {
            Some("assistant") => McpPromptRole::Assistant,
            _ => McpPromptRole::User,
        };
        items.push(McpPromptMessage {
            role,
            content: parse_prompt_content(content),
        });
    }
    Some(McpParts {
        items,
        dropped: dropped.named,
        dropped_unnamed: dropped.unnamed,
    })
}

/// Parses a `resources/read` result, or returns `None` when it has no contents array.
pub(crate) fn parse_resource_contents(result: &Value) -> Option<McpParts<McpResourceContent>> {
    let contents = result.get("contents")?.as_array()?;
    let mut items = Vec::new();
    let mut dropped = DroppedParts::default();
    for (idx, raw) in contents.iter().enumerate() {
        let name = || {
            display_text(raw, "uri", MAX_DROPPED_LABEL_BYTES)
                .map_or_else(|| format!("part {}", idx + 1), |uri| format!("`{uri}`"))
        };
        // Checked first so that parts over the limit are not copied.
        if items.len() >= MAX_RESOURCE_CONTENTS {
            dropped.push(
                name,
                &format!("only {MAX_RESOURCE_CONTENTS} parts are accepted"),
            );
            continue;
        }
        match parse_resource_content(raw) {
            Some(content) => items.push(content),
            None => dropped.push(name, "it has neither text nor data"),
        }
    }
    Some(McpParts {
        items,
        dropped: dropped.named,
        dropped_unnamed: dropped.unnamed,
    })
}

/// Parses `completion/complete` values, dropping any that cannot be typed into
/// a single-line field.
pub(crate) fn parse_completion_values(result: &Value) -> Vec<String> {
    result
        .pointer("/completion/values")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|v| {
                    !v.is_empty() && v.len() <= MAX_NAME_BYTES && !v.chars().any(is_hidden_control)
                })
                .take(MAX_COMPLETION_VALUES)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
