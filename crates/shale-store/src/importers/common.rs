//! Shared intermediate representation, input safety guards, and normalization helpers.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use shale_core::{
    Attachment, ConversationId, ConversationTree, Message, MessageId, ProviderKind, Role,
    truncate_conversation_title,
};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};

use super::types::{ImportSourceFormat, MAX_SHALE_JSON_STRING_BYTES, MAX_SHALE_JSON_STRUCTURE};

// ---------------------------------------------------------------------------
// Input safety guards
// ---------------------------------------------------------------------------

pub(super) fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

pub(super) fn trim_leading_ws(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(idx) => &bytes[idx..],
        None => &[],
    }
}

/// Bounds checked on raw JSON before anything is allocated for its content.
#[derive(Clone, Copy)]
pub(super) struct JsonLimits {
    pub(super) max_depth: usize,
    /// Upper bound on the number of values, where a list or object counts
    /// [`CONTAINER_WEIGHT`] times.
    pub(super) max_structure: usize,
    /// Upper bound on the bytes of one string, as written in the file.
    pub(super) max_string_bytes: usize,
    /// Whether to refuse [`RAW_VALUE_KEY`].
    pub(super) refuse_raw_value_key: bool,
}

impl JsonLimits {
    /// Limits for Shale's own export. The exporter checks the same ones, so that it
    /// never writes a file the importer refuses.
    pub(super) fn shale_json(max_depth: usize) -> Self {
        Self {
            max_depth,
            max_structure: MAX_SHALE_JSON_STRUCTURE,
            max_string_bytes: MAX_SHALE_JSON_STRING_BYTES,
            refuse_raw_value_key: true,
        }
    }

    /// Limits for the exports of other apps, which are read as a whole. Their texts can
    /// hold images, so only the number of values is bounded.
    pub(super) fn other_apps(max_depth: usize) -> Self {
        Self {
            max_depth,
            max_structure: MAX_SHALE_JSON_STRUCTURE,
            max_string_bytes: usize::MAX,
            refuse_raw_value_key: true,
        }
    }
}

/// A small list or object takes several hundred bytes in memory, about four times
/// as much as a plain value inside a longer list.
const CONTAINER_WEIGHT: usize = 4;

/// An object with this key is read by `serde_json` as the JSON inside the string that
/// belongs to it. No other program writes it, and what it holds would not be counted.
const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

/// Whether `quoted`, a JSON string with its quotes, is [`RAW_VALUE_KEY`] in any spelling.
fn is_raw_value_text(quoted: &[u8]) -> bool {
    // Every character can be written as six, such as `\u0024`.
    quoted.len() <= RAW_VALUE_KEY.len() * 6 + 2
        && matches!(quoted.get(1), Some(b'$' | b'\\'))
        && serde_json::from_slice::<String>(quoted).is_ok_and(|text| is_raw_value_key(&text))
}

/// Whether `serde_json` replaces an object with this first key by the JSON in its value.
pub(crate) fn is_raw_value_key(key: &str) -> bool {
    key == RAW_VALUE_KEY
}

/// Verifies that raw JSON/JSONL bytes never exceed `max_depth` nested containers.
pub(super) fn check_json_depth(bytes: &[u8], max_depth: usize) -> StoreResult<()> {
    let limits = JsonLimits {
        max_depth,
        max_structure: usize::MAX,
        max_string_bytes: usize::MAX,
        // The ChatGPT importer leaves out only the conversation that has it.
        refuse_raw_value_key: false,
    };
    check_json_limits(bytes, &limits)
        .map(|_| ())
        .map_err(StoreError::Import)
}

/// Scans raw JSON without allocating. Returns the amount of structure that counts towards
/// `max_structure`, or the reason if the JSON exceeds `limits`.
pub(super) fn check_json_limits(bytes: &[u8], limits: &JsonLimits) -> Result<usize, String> {
    let max_depth = limits.max_depth;
    let mut in_string = false;
    let mut escaped = false;
    let mut string_start = 0;
    let mut depth: usize = 0;
    let mut structure: usize = 0;

    for (position, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
                if position - string_start > limits.max_string_bytes {
                    return Err(format!(
                        "a single text is longer than the maximum of {} bytes",
                        limits.max_string_bytes
                    ));
                }
                if limits.refuse_raw_value_key
                    && is_raw_value_text(&bytes[string_start - 1..=position])
                    && bytes[position + 1..]
                        .iter()
                        .find(|b| !b.is_ascii_whitespace())
                        == Some(&b':')
                {
                    return Err(format!("the JSON uses the reserved key {RAW_VALUE_KEY}"));
                }
            }
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                string_start = position + 1;
            }
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return Err(format!(
                        "JSON nesting depth exceeds maximum allowed limit of {max_depth}"
                    ));
                }
                structure = structure.saturating_add(CONTAINER_WEIGHT);
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            b',' => structure = structure.saturating_add(1),
            _ => {}
        }
        if structure > limits.max_structure {
            return Err(
                "the JSON contains too many separate values to load without using too much memory"
                    .to_owned(),
            );
        }
    }
    Ok(structure)
}

// ---------------------------------------------------------------------------
// Intermediate representation
// ---------------------------------------------------------------------------

pub(super) struct ParsedConversation {
    pub(super) source_id: Option<String>,
    pub(super) title: Option<String>,
    pub(super) created_at: Option<DateTime<Utc>>,
    pub(super) updated_at: Option<DateTime<Utc>>,
    pub(super) body: ParsedBody,
    /// Content that could not be kept in full, without naming the chat: its final
    /// title and ID are added when it is stored. Not reported when the chat exists
    /// already, so a repeated import does not repeat old warnings.
    pub(super) warnings: Vec<String>,
}

pub(super) enum ParsedBody {
    Linear(Vec<ParsedMessage>),
    /// Turns read from explicit Shale export delimiters. Blank ones are real
    /// messages (for example only reasoning or a tool call), so they are kept.
    DelimitedLinear(Vec<ParsedMessage>),
    Graph {
        nodes: Vec<ParsedGraphNode>,
        active_leaf_source_id: Option<String>,
    },
    NativeTree(Box<ConversationTree>),
}

pub(super) struct ParsedMessage {
    pub(super) source_id: Option<String>,
    pub(super) role: Role,
    pub(super) content: String,
    pub(super) reasoning: Option<String>,
    pub(super) model_id: Option<String>,
    pub(super) provider_id: Option<ProviderKind>,
    pub(super) created_at: Option<DateTime<Utc>>,
    pub(super) attachments: Vec<Attachment>,
}

pub(super) struct ParsedGraphNode {
    pub(super) source_id: String,
    pub(super) parent_source_id: Option<String>,
    pub(super) children_order: Vec<String>,
    pub(super) message: Option<ParsedMessage>,
}

// ---------------------------------------------------------------------------
// Deterministic IDs, titles, and fingerprints
// ---------------------------------------------------------------------------

pub(super) fn format_namespace(format: ImportSourceFormat) -> &'static str {
    match format {
        ImportSourceFormat::ChatGpt => "chatgpt",
        ImportSourceFormat::Claude => "claude",
        ImportSourceFormat::CherryStudio => "cherrystudio",
        ImportSourceFormat::Chatbox => "chatbox",
        ImportSourceFormat::OpenWebUi => "openwebui",
        ImportSourceFormat::ShaleJson => "shale",
        ImportSourceFormat::Markdown => "markdown",
        ImportSourceFormat::Jsonl => "jsonl",
    }
}

/// Derives a deterministic UUID from `(kind, a, b)` using 128-bit FNV-1a.
pub(super) fn derive_uuid(kind: &str, a: &str, b: &str) -> Uuid {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h: u128 = OFFSET;
    for byte in kind
        .bytes()
        .chain(std::iter::once(0))
        .chain(a.bytes())
        .chain(std::iter::once(0))
        .chain(b.bytes())
    {
        h ^= u128::from(byte);
        h = h.wrapping_mul(PRIME);
    }
    h ^= h >> 67;
    h = h.wrapping_mul(PRIME);
    h ^= h >> 59;
    uuid::Builder::from_custom_bytes(h.to_be_bytes()).into_uuid()
}

pub(super) fn resolve_conversation_id(
    format: ImportSourceFormat,
    source_id: Option<&str>,
    fallback_fingerprint: &str,
) -> ConversationId {
    let ns = format!("{}-conversation", format_namespace(format));
    if let Some(id) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(uuid) = Uuid::parse_str(id) {
            return ConversationId::from_uuid(uuid);
        }
        return ConversationId::from_uuid(derive_uuid(&ns, id, ""));
    }
    ConversationId::from_uuid(derive_uuid(&ns, fallback_fingerprint, ""))
}

pub(super) fn resolve_message_id(
    format: ImportSourceFormat,
    conv_id: ConversationId,
    source_id: Option<&str>,
    index: usize,
    force_derived: bool,
) -> MessageId {
    let ns = format!("{}-message", format_namespace(format));
    let conv_key = conv_id.to_string();
    if let Some(id) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !force_derived && let Ok(uuid) = Uuid::parse_str(id) {
            return MessageId::from_uuid(uuid);
        }
        return MessageId::from_uuid(derive_uuid(&ns, &conv_key, id));
    }
    MessageId::from_uuid(derive_uuid(&ns, &conv_key, &format!("idx:{index}")))
}

/// Builds a one-line conversation title from message text.
pub(crate) fn truncate_title(text: &str) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_conversation_title(&single_line)
}

pub(super) fn derive_title(explicit: Option<&str>, messages: &[Message]) -> String {
    explicit
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == Role::User)
                .or_else(|| messages.first())
                .map(|m| truncate_title(&m.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Untitled".to_owned())
}

pub(super) fn compute_fingerprint(title: Option<&str>, messages: &[ParsedMessage]) -> String {
    let mut fp = String::new();
    if let Some(t) = title {
        fp.push_str(t.trim());
    }
    fp.push('\0');
    for msg in messages.iter().take(6) {
        fp.push_str(match msg.role {
            Role::System => "s:",
            Role::User => "u:",
            Role::Assistant => "a:",
            Role::Tool => "t:",
        });
        for ch in msg.content.chars().take(128) {
            fp.push(ch);
        }
        fp.push('\0');
    }
    fp.push_str(&messages.len().to_string());
    fp
}

// ---------------------------------------------------------------------------
// Shared normalization helpers
// ---------------------------------------------------------------------------

pub(super) fn micros_to_dt(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or(DateTime::UNIX_EPOCH)
}

pub(super) fn parse_role(raw: &str) -> Option<Role> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" | "human" | "you" | "prompt" => Some(Role::User),
        "assistant" | "ai" | "bot" | "model" | "claude" | "chatgpt" | "gpt" | "gemini" => {
            Some(Role::Assistant)
        }
        "system" | "developer" => Some(Role::System),
        "tool" | "function" => Some(Role::Tool),
        _ => None,
    }
}

pub(super) fn infer_provider(
    role: Role,
    model_id: Option<&str>,
    default_provider: Option<ProviderKind>,
) -> Option<ProviderKind> {
    if role != Role::Assistant {
        return None;
    }
    if let Some(model) = model_id.map(str::trim).filter(|m| !m.is_empty()) {
        let lower = model.to_ascii_lowercase();
        if lower.contains('/') {
            return Some(ProviderKind::OpenRouter);
        }
        if lower.starts_with("claude") {
            return Some(ProviderKind::Anthropic);
        }
        if lower.starts_with("gpt")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.starts_with("chatgpt")
        {
            return Some(ProviderKind::OpenAi);
        }
        if lower.starts_with("gemini") || lower.starts_with("gemma") {
            return Some(ProviderKind::Google);
        }
    }
    default_provider
}

pub(super) fn parse_timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let val = value?;
    match val {
        Value::Null => None,
        Value::String(s) => parse_timestamp_str(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                parse_unix_number(i as f64)
            } else if let Some(u) = n.as_u64() {
                parse_unix_number(u as f64)
            } else {
                n.as_f64().and_then(parse_unix_number)
            }
        }
        _ => None,
    }
}

pub(super) fn parse_timestamp_str(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f UTC",
        "%Y-%m-%d %H:%M UTC",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    if let Ok(num) = s.parse::<f64>() {
        return parse_unix_number(num);
    }
    None
}

fn parse_unix_number(num: f64) -> Option<DateTime<Utc>> {
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    // Seconds (0 .. 1e11), milliseconds (1e11 .. 1e14), microseconds (1e14 .. 1e17), nanoseconds (1e17 .. 1e20)
    let micros = if num < 1.0e11 {
        (num * 1_000_000.0).round() as i64
    } else if num < 1.0e14 {
        (num * 1_000.0).round() as i64
    } else if num < 1.0e17 {
        num.round() as i64
    } else if num < 1.0e20 {
        (num / 1_000.0).round() as i64
    } else {
        return None;
    };
    DateTime::from_timestamp_micros(micros)
}

pub(super) fn extract_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Longest model name kept. It is stored with every reply, so a crafted long one
/// would be multiplied by the number of messages.
pub(crate) const MAX_MODEL_NAME_BYTES: usize = 256;

pub(super) fn extract_model_name(val: Option<&Value>) -> Option<String> {
    let name = match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Object(o) => extract_str(o, &["id", "model", "name", "slug"]),
        _ => None,
    };
    name.filter(|name| name.len() <= MAX_MODEL_NAME_BYTES)
}

/// Extracts text and optional reasoning from either a plain string or an array
/// of structured content blocks (`text`, `main_text`, `thinking`, `reasoning`).
pub(super) fn extract_content_and_reasoning(value: Option<&Value>) -> (String, Option<String>) {
    extract_content_blocks(value, "\n", |_| None)
}

/// Like [`extract_content_and_reasoning`], joining text blocks with `separator`
/// and offering every block of an unknown type to `render_other`, whose text is
/// inserted at the position of that block.
pub(super) fn extract_content_blocks(
    value: Option<&Value>,
    separator: &str,
    mut render_other: impl FnMut(&serde_json::Map<String, Value>) -> Option<String>,
) -> (String, Option<String>) {
    let Some(val) = value else {
        return (String::new(), None);
    };
    match val {
        Value::String(s) => (s.clone(), None),
        Value::Array(parts) => {
            let mut text_parts: Vec<String> = Vec::new();
            let mut reasoning_parts: Vec<String> = Vec::new();
            for part in parts {
                match part {
                    Value::String(s) if !s.is_empty() => text_parts.push(s.clone()),
                    Value::Object(obj) => {
                        let ptype = obj
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("text")
                            .to_ascii_lowercase();
                        match ptype.as_str() {
                            "thinking" | "reasoning" | "thought" => {
                                if let Some(t) = obj
                                    .get("thinking")
                                    .or_else(|| obj.get("text"))
                                    .or_else(|| obj.get("content"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    reasoning_parts.push(t.to_owned());
                                }
                            }
                            "text" | "main_text" | "output_text" | "input_text" | "markdown" => {
                                if let Some(t) = obj
                                    .get("text")
                                    .or_else(|| obj.get("content"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    text_parts.push(t.to_owned());
                                }
                            }
                            "image" | "image_url" => {
                                text_parts.push("*[image omitted]*".to_owned());
                            }
                            _ => text_parts.extend(render_other(obj)),
                        }
                    }
                    _ => {}
                }
            }
            let reasoning = if reasoning_parts.is_empty() {
                None
            } else {
                Some(reasoning_parts.join("\n\n"))
            };
            (text_parts.join(separator), reasoning)
        }
        Value::Object(obj) => {
            let text = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            (text, None)
        }
        _ => (String::new(), None),
    }
}
