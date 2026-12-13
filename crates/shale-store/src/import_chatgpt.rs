//! Streaming importer for ChatGPT data exports (`conversations.json`).
//!
//! # Input
//! * a single `conversations.json`,
//! * sharded `conversations-000.json`, `conversations-001.json`, … files, or
//! * a directory containing either layout.
//!
//! Each file is a top-level JSON array that can reach hundreds of megabytes, so
//! it is never loaded whole: a serde `Visitor::visit_seq` hands one conversation
//! at a time to the converter, which commits it in its own SQLite transaction
//! and drops it before the next one is parsed.
//!
//! # Conversion
//! ChatGPT stores each conversation as a `mapping` graph of nodes, many of which
//! are not user-visible (hidden system prompts, tool invocations, tool output,
//! reasoning summaries). Those nodes are dropped, and every surviving node is
//! re-parented onto its nearest surviving ancestor so that **every branch point
//! (edited prompts, regenerated answers) is preserved**. Sibling timestamps are
//! forced strictly increasing in the original `children` order so the branch
//! selector (`< 2/3 >`) matches ChatGPT.
//!
//! Identifiers are deterministic: UUID node ids are kept as-is and any other id
//! is hashed into a UUID, so re-importing the same export is idempotent.
//! Conversations that already exist locally are skipped, never overwritten.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::de::{self, DeserializeOwned, DeserializeSeed, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, ConversationTree,
    Message, MessageId, MessageStatus, ProviderKind, Role,
};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo::{conversation_exists_tx, insert_conversation_tx, insert_message_tx};

/// Outcome counters for an import run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Conversations newly written to the database.
    pub imported_conversations: u64,
    /// Messages newly written to the database.
    pub imported_messages: u64,
    /// Conversations skipped because they already exist locally.
    pub skipped_existing: u64,
    /// Conversations skipped because they were malformed or had no visible messages.
    pub skipped_invalid: u64,
}

impl ImportReport {
    fn processed(&self) -> u64 {
        self.imported_conversations + self.skipped_existing + self.skipped_invalid
    }

    /// Human-readable one-line summary.
    #[must_use]
    pub fn summary(&self) -> String {
        let skipped = self.skipped_existing + self.skipped_invalid;
        format!(
            "Imported {} conversations ({} messages), skipped {skipped}",
            self.imported_conversations, self.imported_messages
        )
    }

    fn merge(&mut self, other: Self) {
        self.imported_conversations += other.imported_conversations;
        self.imported_messages += other.imported_messages;
        self.skipped_existing += other.skipped_existing;
        self.skipped_invalid += other.skipped_invalid;
    }
}

/// How often (in processed conversations) the progress callback fires.
const PROGRESS_INTERVAL: u64 = 25;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Imports a ChatGPT export from a file or a directory of shards.
pub fn import_chatgpt_export(store: &Store, path: &Path) -> StoreResult<ImportReport> {
    import_chatgpt_export_with_progress(store, path, |_| {})
}

/// Like [`import_chatgpt_export`], invoking `progress` every few conversations
/// with the running totals.
pub fn import_chatgpt_export_with_progress(
    store: &Store,
    path: &Path,
    mut progress: impl FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let files = collect_input_files(path)?;
    let mut total = ImportReport::default();
    for file in files {
        let reader = BufReader::with_capacity(256 * 1024, File::open(&file)?);
        let report = run_import(store, reader, &mut |partial| {
            let mut running = total;
            running.merge(*partial);
            progress(&running);
        })?;
        total.merge(report);
    }
    if total.imported_messages > 0 {
        store.optimize_fts()?;
    }
    progress(&total);
    Ok(total)
}

/// Imports from any reader producing a `conversations.json` array.
pub fn import_chatgpt_reader<R: Read>(store: &Store, reader: R) -> StoreResult<ImportReport> {
    run_import(store, reader, &mut |_| {})
}

fn collect_input_files(path: &Path) -> StoreResult<Vec<PathBuf>> {
    let meta = std::fs::metadata(path)?;
    if meta.is_file() {
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            return Err(StoreError::Import(
                "zip archives are not read directly; unzip the export and import \
                 `conversations.json` (or the extracted folder)"
                    .to_owned(),
            ));
        }
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("conversations") && n.ends_with(".json"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(StoreError::Import(format!(
            "no conversations*.json files found in {}",
            path.display()
        )));
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

fn run_import<R: Read>(
    store: &Store,
    reader: R,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::default();
    stream_conversations(reader, |raw| {
        match raw {
            None => report.skipped_invalid += 1,
            Some(raw) => match import_one(store, &raw)? {
                Outcome::Imported(n) => {
                    report.imported_conversations += 1;
                    report.imported_messages += n;
                }
                Outcome::SkippedExisting => report.skipped_existing += 1,
                Outcome::Invalid(reason) => {
                    tracing::debug!(%reason, "skipped ChatGPT conversation");
                    report.skipped_invalid += 1;
                }
            },
        }
        if report.processed() % PROGRESS_INTERVAL == 0 {
            progress(&report);
        }
        Ok(())
    })?;
    Ok(report)
}

/// Element wrapper that never fails on a type mismatch: it consumes the whole
/// JSON value first so one malformed conversation cannot desynchronise the
/// stream, then attempts the typed conversion.
struct LenientConversation(Option<RawConversation>);

impl<'de> Deserialize<'de> for LenientConversation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Self(RawConversation::deserialize(value).ok()))
    }
}

struct SeqVisitor<'a, F> {
    callback: &'a mut F,
    error: &'a mut Option<StoreError>,
}

impl<'de, F> Visitor<'de> for SeqVisitor<'_, F>
where
    F: FnMut(Option<RawConversation>) -> StoreResult<()>,
{
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON array of ChatGPT conversations")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(item) = seq.next_element::<LenientConversation>()? {
            if let Err(e) = (self.callback)(item.0) {
                *self.error = Some(e);
                return Err(de::Error::custom("import aborted"));
            }
        }
        Ok(())
    }
}

struct SeqSeed<'a, F> {
    callback: &'a mut F,
    error: &'a mut Option<StoreError>,
}

impl<'de, F> DeserializeSeed<'de> for SeqSeed<'_, F>
where
    F: FnMut(Option<RawConversation>) -> StoreResult<()>,
{
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(SeqVisitor {
            callback: self.callback,
            error: self.error,
        })
    }
}

fn stream_conversations<R: Read>(
    reader: R,
    mut callback: impl FnMut(Option<RawConversation>) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut error: Option<StoreError> = None;
    let mut de = serde_json::Deserializer::from_reader(reader);
    let result = SeqSeed {
        callback: &mut callback,
        error: &mut error,
    }
    .deserialize(&mut de);
    if let Some(e) = error {
        return Err(e);
    }
    result.map_err(|e| StoreError::Import(format!("invalid conversations JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("trailing data after conversations array: {e}")))
}

// ---------------------------------------------------------------------------
// Raw (tolerant) export schema
// ---------------------------------------------------------------------------

fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

#[derive(Deserialize, Default)]
struct RawConversation {
    #[serde(default, deserialize_with = "lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    title: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    create_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    update_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    current_node: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    default_model_slug: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    mapping: HashMap<String, RawNode>,
}

#[derive(Deserialize, Default)]
struct RawNode {
    #[serde(default, deserialize_with = "lenient")]
    parent: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    children: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    message: Option<RawMessage>,
}

#[derive(Deserialize, Default)]
struct RawAuthor {
    #[serde(default, deserialize_with = "lenient")]
    role: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawMessage {
    #[serde(default, deserialize_with = "lenient")]
    author: RawAuthor,
    #[serde(default, deserialize_with = "lenient")]
    create_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    recipient: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    channel: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    metadata: Option<Value>,
}

// ---------------------------------------------------------------------------
// Deterministic identifiers
// ---------------------------------------------------------------------------

/// Derives a stable UUID from `(kind, a, b)` using 128-bit FNV-1a.
///
/// This only needs to be deterministic and collision-resistant enough for
/// identifier derivation within one user's archive; it is not a security hash.
fn derive_uuid(kind: &str, a: &str, b: &str) -> Uuid {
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
    // Final avalanche so trailing-byte differences reach every output byte.
    h ^= h >> 67;
    h = h.wrapping_mul(PRIME);
    h ^= h >> 59;
    uuid::Builder::from_custom_bytes(h.to_be_bytes()).into_uuid()
}

fn conversation_id_for(raw: &RawConversation) -> Option<ConversationId> {
    let key = raw
        .conversation_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| raw.id.as_deref().filter(|s| !s.trim().is_empty()))?;
    Some(match Uuid::parse_str(key.trim()) {
        Ok(u) => ConversationId::from_uuid(u),
        Err(_) => ConversationId::from_uuid(derive_uuid("chatgpt-conversation", key, "")),
    })
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

enum Outcome {
    Imported(u64),
    SkippedExisting,
    Invalid(String),
}

fn import_one(store: &Store, raw: &RawConversation) -> StoreResult<Outcome> {
    let Some(conv_id) = conversation_id_for(raw) else {
        return Ok(Outcome::Invalid("conversation has no id".into()));
    };
    if store.conversation_exists(conv_id)? {
        return Ok(Outcome::SkippedExisting);
    }

    let mut tree = match convert(raw, conv_id, false) {
        Ok(t) => t,
        Err(reason) => return Ok(Outcome::Invalid(reason)),
    };

    let written = store.with_tx(|tx| {
        if conversation_exists_tx(tx, conv_id)? {
            return Ok(None);
        }
        // Node ids copied between conversations (shared/forked chats) would
        // collide on the unique message id: fall back to derived ids.
        let mut collides = false;
        for msg in tree.all_messages() {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM messages WHERE id = ?1",
                    [msg.id.to_string()],
                    |r| r.get(0),
                )
                .ok();
            if exists.is_some() {
                collides = true;
                break;
            }
        }
        if collides {
            tree = match convert(raw, conv_id, true) {
                Ok(t) => t,
                Err(reason) => return Ok(Some(Err(reason))),
            };
        }

        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        insert_conversation_tx(tx, tree.conversation())?;
        for m in &messages {
            insert_message_tx(tx, m)?;
        }
        Ok(Some(Ok(messages.len() as u64)))
    });

    match written {
        Ok(None) => Ok(Outcome::SkippedExisting),
        Ok(Some(Ok(n))) => Ok(Outcome::Imported(n)),
        Ok(Some(Err(reason))) => Ok(Outcome::Invalid(reason)),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, msg)))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Ok(Outcome::Invalid(format!(
                "constraint violation: {}",
                msg.unwrap_or_default()
            )))
        }
        Err(e) => Err(e),
    }
}

/// Internal result returned by [`import_chatgpt_in_tx`] for the universal importer.
pub(crate) struct ChatGptTxReport {
    pub imported_conversations: u64,
    pub imported_messages: u64,
    pub skipped: u64,
    pub warnings: Vec<String>,
}

/// Streams a ChatGPT JSON export slice inside an existing SQLite transaction
/// with a hard cumulative message bound so oversized or truncated exports roll
/// back atomically.
pub(crate) fn import_chatgpt_in_tx(
    tx: &rusqlite::Transaction<'_>,
    bytes: &[u8],
    skip_existing: bool,
    max_messages: usize,
    existing_messages: u64,
) -> StoreResult<ChatGptTxReport> {
    const MAX_WARNINGS: usize = 256;

    let mut report = ChatGptTxReport {
        imported_conversations: 0,
        imported_messages: 0,
        skipped: 0,
        warnings: Vec::new(),
    };
    let max_messages_u64 = u64::try_from(max_messages).unwrap_or(u64::MAX);

    let push_warning = |warnings: &mut Vec<String>, msg: String| {
        if warnings.len() < MAX_WARNINGS {
            warnings.push(msg);
        }
    };

    let mut process_raw = |raw: Option<RawConversation>| -> StoreResult<()> {
        let Some(raw) = raw else {
            report.skipped += 1;
            push_warning(
                &mut report.warnings,
                "skipped malformed ChatGPT conversation entry".to_owned(),
            );
            return Ok(());
        };

        let Some(orig_conv_id) = conversation_id_for(&raw) else {
            report.skipped += 1;
            push_warning(
                &mut report.warnings,
                "skipped ChatGPT conversation without id".to_owned(),
            );
            return Ok(());
        };

        let (conv_id, force_derived_ids) = if conversation_exists_tx(tx, orig_conv_id)? {
            if skip_existing {
                report.skipped += 1;
                return Ok(());
            }
            (ConversationId::new(), true)
        } else {
            (orig_conv_id, false)
        };

        let mut tree = match convert(&raw, conv_id, force_derived_ids) {
            Ok(t) => t,
            Err(reason) => {
                report.skipped += 1;
                push_warning(
                    &mut report.warnings,
                    format!("skipped ChatGPT conversation {orig_conv_id}: {reason}"),
                );
                return Ok(());
            }
        };

        let msg_count = tree.len() as u64;
        if existing_messages
            .saturating_add(report.imported_messages)
            .saturating_add(msg_count)
            > max_messages_u64
        {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {max_messages}"
            )));
        }

        if !force_derived_ids {
            let mut collides = false;
            for msg in tree.all_messages() {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM messages WHERE id = ?1",
                        [msg.id.to_string()],
                        |r| r.get(0),
                    )
                    .ok();
                if exists.is_some() {
                    collides = true;
                    break;
                }
            }
            if collides {
                tree = match convert(&raw, conv_id, true) {
                    Ok(t) => t,
                    Err(reason) => {
                        report.skipped += 1;
                        push_warning(
                            &mut report.warnings,
                            format!("skipped ChatGPT conversation {orig_conv_id}: {reason}"),
                        );
                        return Ok(());
                    }
                };
            }
        }

        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        insert_conversation_tx(tx, tree.conversation())?;
        for m in &messages {
            insert_message_tx(tx, m)?;
        }
        report.imported_conversations += 1;
        report.imported_messages += messages.len() as u64;
        Ok(())
    };

    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &bytes[idx..]);
    if trimmed.first() == Some(&b'{') {
        let single: RawConversation = serde_json::from_slice(trimmed)
            .map_err(|e| StoreError::Import(format!("invalid ChatGPT conversation JSON: {e}")))?;
        process_raw(Some(single))?;
    } else {
        stream_conversations(trimmed, process_raw)?;
    }

    Ok(report)
}

struct Kept {
    role: Role,
    text: String,
    model: Option<String>,
    time_micros: Option<i64>,
    attachments: Vec<RawAttachment>,
}

struct RawAttachment {
    name: String,
    mime_type: String,
    size_bytes: u64,
}

enum Class {
    Keep(Kept),
    /// Dropped from the tree, but its text is reasoning for the next assistant answer.
    Thoughts(String),
    Drop,
}

fn secs_to_micros(secs: f64) -> Option<i64> {
    if secs.is_finite() && (0.0..1.0e12).contains(&secs) {
        Some((secs * 1_000_000.0).round() as i64)
    } else {
        None
    }
}

/// Removes ChatGPT citation/entity markers (`U+E200 … U+E201`) and any stray
/// private-use characters in `U+E200..=U+E2FF`.
fn strip_markers(text: &str) -> String {
    const OPEN: char = '\u{E200}';
    const CLOSE: char = '\u{E201}';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len_utf8()..];
        match after.find(CLOSE) {
            Some(end) => rest = &after[end + CLOSE.len_utf8()..],
            None => rest = after,
        }
    }
    out.push_str(rest);
    out.retain(|c| !('\u{E200}'..='\u{E2FF}').contains(&c));
    out
}

fn content_text(content: &Value, assistant_code_visible: bool) -> Option<String> {
    let ctype = content
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    match ctype {
        "text" | "multimodal_text" => {
            let parts = content.get("parts")?.as_array()?;
            let mut pieces: Vec<String> = Vec::new();
            for part in parts {
                match part {
                    Value::String(s) if !s.is_empty() => pieces.push(s.clone()),
                    Value::Object(o)
                        if o.get("content_type").and_then(Value::as_str)
                            == Some("image_asset_pointer") =>
                    {
                        pieces.push("*[image omitted]*".to_owned());
                    }
                    _ => {}
                }
            }
            Some(pieces.join("\n"))
        }
        "code" if assistant_code_visible => {
            let text = content.get("text")?.as_str()?;
            let lang = content
                .get("language")
                .and_then(Value::as_str)
                .filter(|l| !l.is_empty() && *l != "unknown")
                .unwrap_or("");
            Some(format!("```{lang}\n{text}\n```"))
        }
        _ => None,
    }
}

fn thoughts_text(content: &Value) -> Option<String> {
    let thoughts = content.get("thoughts")?.as_array()?;
    let summaries: Vec<&str> = thoughts
        .iter()
        .filter_map(|t| t.get("summary").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if summaries.is_empty() {
        None
    } else {
        Some(summaries.join("\n\n"))
    }
}

fn classify(msg: &RawMessage, default_model: Option<&str>) -> Class {
    let Some(content) = msg.content.as_ref() else {
        return Class::Drop;
    };
    let role_str = msg.author.role.as_deref().unwrap_or("");
    let ctype = content
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    let meta = msg.metadata.as_ref();

    if role_str == "assistant" && ctype == "thoughts" {
        return thoughts_text(&strip_markers_value(content)).map_or(Class::Drop, Class::Thoughts);
    }

    let hidden = meta
        .and_then(|m| m.get("is_visually_hidden_from_conversation"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if hidden {
        return Class::Drop;
    }

    let role = match role_str {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        _ => return Class::Drop,
    };

    let recipient_visible = msg
        .recipient
        .as_deref()
        .is_none_or(|r| r.is_empty() || r == "all");
    if role == Role::Assistant && !recipient_visible {
        return Class::Drop;
    }
    match msg.channel.as_deref() {
        Some("analysis") if role == Role::Assistant => {
            return content_text(content, false)
                .map(|t| strip_markers(&t))
                .filter(|t| !t.trim().is_empty())
                .map_or(Class::Drop, Class::Thoughts);
        }
        Some("commentary") => return Class::Drop,
        _ => {}
    }

    let Some(text) = content_text(content, role == Role::Assistant) else {
        return Class::Drop;
    };
    let text = strip_markers(&text);
    if text.trim().is_empty() {
        return Class::Drop;
    }

    let model = if role == Role::Assistant {
        meta.and_then(|m| m.get("model_slug"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };

    let attachments = meta
        .and_then(|m| m.get("attachments"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| {
                    let obj = a.as_object()?;
                    Some(RawAttachment {
                        name: obj
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("attachment")
                            .to_owned(),
                        mime_type: obj
                            .get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream")
                            .to_owned(),
                        size_bytes: obj
                            .get("size")
                            .or_else(|| obj.get("size_bytes"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Class::Keep(Kept {
        role,
        text,
        model,
        time_micros: msg.create_time.and_then(secs_to_micros),
        attachments,
    })
}

fn strip_markers_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(strip_markers(s)),
        Value::Array(a) => Value::Array(a.iter().map(strip_markers_value).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), strip_markers_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn micros_to_dt(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or(DateTime::UNIX_EPOCH)
}

fn truncate_title(text: &str) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{}…", head.trim_end())
    } else {
        head
    }
}

/// Converts one raw conversation into a validated [`ConversationTree`].
///
/// With `derived_ids` every node id is hashed (instead of reusing UUID node
/// ids) to avoid collisions with messages of other conversations.
fn convert(
    raw: &RawConversation,
    conv_id: ConversationId,
    derived_ids: bool,
) -> Result<ConversationTree, String> {
    let mapping = &raw.mapping;
    if mapping.is_empty() {
        return Err("empty mapping".into());
    }
    let hop_cap = mapping.len() + 1;
    let default_model = raw.default_model_slug.as_deref().filter(|s| !s.is_empty());

    // 1. Classify every node.
    let mut kept: HashMap<&str, Kept> = HashMap::new();
    let mut thoughts: HashMap<&str, String> = HashMap::new();
    for (key, node) in mapping {
        let Some(msg) = node.message.as_ref() else {
            continue;
        };
        match classify(msg, default_model) {
            Class::Keep(k) => {
                kept.insert(key.as_str(), k);
            }
            Class::Thoughts(t) => {
                thoughts.insert(key.as_str(), t);
            }
            Class::Drop => {}
        }
    }
    if kept.is_empty() {
        return Err("no visible messages".into());
    }

    // 2. Original traversal order (pre-order over `children` arrays) so sibling
    //    order matches ChatGPT even across dropped intermediate nodes.
    let mut roots: Vec<&str> = mapping
        .iter()
        .filter(|(_, n)| n.parent.as_deref().is_none_or(|p| !mapping.contains_key(p)))
        .map(|(k, _)| k.as_str())
        .collect();
    roots.sort_unstable();
    let mut all_keys: Vec<&str> = mapping.keys().map(String::as_str).collect();
    all_keys.sort_unstable();
    let mut visit_index: HashMap<&str, usize> = HashMap::with_capacity(mapping.len());
    for start in roots.into_iter().chain(all_keys) {
        if visit_index.contains_key(start) {
            continue;
        }
        let mut stack = vec![start];
        while let Some(key) = stack.pop() {
            if visit_index.contains_key(key) {
                continue;
            }
            visit_index.insert(key, visit_index.len());
            if let Some(node) = mapping.get(key) {
                for child in node.children.iter().rev() {
                    if let Some((ck, _)) = mapping.get_key_value(child.as_str()) {
                        stack.push(ck.as_str());
                    }
                }
            }
        }
    }

    // 3. Re-parent through dropped nodes; collect reasoning along the way.
    //    Returns (nearest kept ancestor, dropped nodes passed, innermost first).
    let resolve = |start: Option<&str>| -> (Option<&str>, Vec<&str>) {
        let mut passed = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut cursor = start;
        for _ in 0..hop_cap {
            let Some(key) = cursor else {
                return (None, passed);
            };
            let Some((k, node)) = mapping.get_key_value(key) else {
                return (None, passed);
            };
            if !visited.insert(k.as_str()) {
                return (None, passed);
            }
            if kept.contains_key(k.as_str()) {
                return (Some(k.as_str()), passed);
            }
            passed.push(k.as_str());
            cursor = node.parent.as_deref();
        }
        (None, passed)
    };

    let mut kept_parent: HashMap<&str, Option<&str>> = HashMap::with_capacity(kept.len());
    let mut reasoning: HashMap<&str, String> = HashMap::new();
    for (&key, k) in &kept {
        let (parent, passed) = resolve(mapping[key].parent.as_deref());
        kept_parent.insert(key, parent);
        if k.role == Role::Assistant {
            let text: Vec<&str> = passed
                .iter()
                .rev()
                .filter_map(|p| thoughts.get(p).map(String::as_str))
                .collect();
            if !text.is_empty() {
                reasoning.insert(key, text.join("\n\n"));
            }
        }
    }

    // 4. Kept-tree adjacency, siblings ordered by original traversal order.
    let mut children: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    for (&key, &parent) in &kept_parent {
        children.entry(parent).or_default().push(key);
    }
    for list in children.values_mut() {
        list.sort_by_key(|k| visit_index.get(k).copied().unwrap_or(usize::MAX));
    }

    // 5. Timestamps: strictly increasing among siblings, children after parents.
    let min_msg_time = kept.values().filter_map(|k| k.time_micros).min();
    let base_root = raw
        .create_time
        .and_then(secs_to_micros)
        .or(min_msg_time)
        .or_else(|| raw.update_time.and_then(secs_to_micros))
        .unwrap_or_else(|| Utc::now().timestamp_micros());
    let mut times: HashMap<&str, i64> = HashMap::with_capacity(kept.len());
    let mut queue: std::collections::VecDeque<Option<&str>> = std::collections::VecDeque::new();
    queue.push_back(None);
    while let Some(parent) = queue.pop_front() {
        let parent_time = parent.and_then(|p| times.get(p).copied());
        let mut last_sibling: Option<i64> = None;
        for &key in children.get(&parent).map_or(&[][..], Vec::as_slice) {
            let own = kept[key].time_micros;
            let mut t = match parent_time {
                Some(pt) => own.unwrap_or(pt + 1).max(pt + 1),
                None => own.unwrap_or(base_root),
            };
            if let Some(prev) = last_sibling {
                t = t.max(prev + 1);
            }
            last_sibling = Some(t);
            times.insert(key, t);
            queue.push_back(Some(key));
        }
    }
    if times.len() != kept.len() {
        return Err("cyclic parent references".into());
    }

    // 6. Identifiers.
    let message_id = |key: &str| -> MessageId {
        if !derived_ids && let Ok(u) = Uuid::parse_str(key) {
            return MessageId::from_uuid(u);
        }
        MessageId::from_uuid(derive_uuid("chatgpt-message", &conv_id.to_string(), key))
    };

    // 7. Messages, in deterministic order.
    let mut keys: Vec<&str> = kept.keys().copied().collect();
    keys.sort_by_key(|k| (times[k], visit_index.get(k).copied().unwrap_or(usize::MAX)));
    let mut messages: Vec<Message> = Vec::with_capacity(keys.len());
    for key in keys {
        let k = &kept[key];
        let id = message_id(key);
        let attachments = k
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                id: AttachmentId::from_uuid(derive_uuid(
                    "chatgpt-attachment",
                    &id.to_string(),
                    &i.to_string(),
                )),
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                kind: if a.mime_type.starts_with("image/") {
                    AttachmentKind::Image
                } else {
                    AttachmentKind::File
                },
                size_bytes: a.size_bytes,
                path: None,
                data_base64: None,
            })
            .collect();
        messages.push(Message {
            id,
            conversation_id: conv_id,
            parent_id: kept_parent[key].flatten_id(&message_id),
            role: k.role,
            content: k.text.clone(),
            reasoning: reasoning.get(key).cloned(),
            model_id: k.model.clone(),
            provider_id: (k.role == Role::Assistant).then_some(ProviderKind::OpenAi),
            attachments,
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: micros_to_dt(times[key]),
            status: MessageStatus::Complete,
        });
    }

    // 8. Conversation header.
    let min_time = times.values().copied().min().unwrap_or(0);
    let max_time = times.values().copied().max().unwrap_or(0);
    let title = raw
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == Role::User)
                .map(|m| truncate_title(&m.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Untitled".to_owned());

    let active_leaf = raw.current_node.as_deref().and_then(|cur| {
        if kept.contains_key(cur) {
            Some(cur)
        } else {
            resolve(Some(cur)).0
        }
    });

    let conversation = Conversation {
        id: conv_id,
        title,
        folder_id: None,
        pinned: false,
        preset_id: None,
        created_at: micros_to_dt(raw.create_time.and_then(secs_to_micros).unwrap_or(min_time)),
        updated_at: micros_to_dt(raw.update_time.and_then(secs_to_micros).unwrap_or(max_time)),
        active_leaf: active_leaf.map(&message_id),
    };

    ConversationTree::from_messages(conversation, messages).map_err(|e| e.to_string())
}

/// Maps an optional kept-parent key to its [`MessageId`].
trait FlattenId {
    fn flatten_id(self, f: &impl Fn(&str) -> MessageId) -> Option<MessageId>;
}

impl FlattenId for Option<&str> {
    fn flatten_id(self, f: &impl Fn(&str) -> MessageId) -> Option<MessageId> {
        self.map(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_citation_markers_and_stray_private_use_chars() {
        assert_eq!(strip_markers("a \u{E200}cite\u{E202}turn0\u{E201}b"), "a b");
        assert_eq!(strip_markers("x\u{E200}unterminated"), "xunterminated");
        assert_eq!(strip_markers("plain"), "plain");
        assert_eq!(strip_markers("\u{E205}z"), "z");
    }

    #[test]
    fn derived_uuids_are_stable_and_distinct() {
        let a = derive_uuid("k", "conv", "node-1");
        assert_eq!(a, derive_uuid("k", "conv", "node-1"));
        assert_ne!(a, derive_uuid("k", "conv", "node-2"));
        assert_ne!(a, derive_uuid("k", "conv2", "node-1"));
    }

    #[test]
    fn title_truncation_is_char_safe() {
        let long = "é".repeat(100);
        let t = truncate_title(&long);
        assert!(t.chars().count() <= 61);
        assert!(t.ends_with('…'));
        assert_eq!(truncate_title("  hi\n there "), "hi there");
    }
}
