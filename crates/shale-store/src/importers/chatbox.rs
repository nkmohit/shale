//! Parser for Chatbox exports: V1 JSON, V2 per-session JSON files, V3 per-session JSONL
//! files, and the legacy `chat-sessions` array.
//!
//! Only session records are read. Settings, which may hold API keys, are ignored.
//!
//! Chatbox's public documentation describes V3 only in outline: a head row, thread rows
//! and message rows, with the orders called `siblingOrder` and `threadOrder`. All
//! other names are assumed, because no real V3 file was available:
//!
//! - the type of a row: `type`, `recordType`, `kind`, and the values in [`RowKind::named`]
//! - the object that holds the content of a row: [`WRAPPER_KEYS`]
//! - the links of a message: `threadId`, `parentId`, `parentMessageId`
//!
//! A row is therefore used only if it is recognized as a message, a thread, or the one
//! head row, which alone names the chat. Every other row is counted in the warnings of
//! the chat, so that a wrong assumption is visible instead of losing messages silently.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Map, Value};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::attachments::{
    listed_media, media_attachments, placeholder_if_empty, split_media_parts,
};
use super::common::{
    JsonLimits, ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, check_json_limits,
    extract_content_and_reasoning, extract_model_name, extract_str, infer_provider, parse_role,
    parse_timestamp,
};
use super::persist::shortened;
use super::raw_json::{RawFields, list_items, object_fields, parse_part, parse_root};
use super::reasoning::separate_inline_reasoning;
use super::types::ImportReport;

/// Top-level key prefix of the per-session objects in a V1 export.
pub(super) const SESSION_KEY_PREFIX: &str = "session:";
/// Top-level key of the session index in a V1 export.
pub(super) const SESSION_LIST_KEY: &str = "chat-sessions-list";

pub(super) fn parse_chatbox(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let root = parse_root(text, format)?;

    // Note: Intentionally ignore any `settings` section so API keys are never touched.
    let legacy_sessions = if let Some(fields) = object_fields(root, format)? {
        if is_v1_export(fields.keys()) {
            return parse_v1_sessions(&fields, report);
        }
        let sessions = match fields
            .get("chat-sessions")
            .or_else(|| fields.get("chatSessions"))
        {
            Some(sessions) => list_items(sessions, format)?,
            None => None,
        };
        sessions.ok_or_else(|| {
            StoreError::Import(
                "Chatbox export has no `chat-sessions-list`, `session:<id>`, or \
                 `chat-sessions` data"
                    .to_owned(),
            )
        })?
    } else {
        list_items(root, format)?.ok_or_else(|| {
            StoreError::Import("Chatbox export must be a JSON object or array".to_owned())
        })?
    };

    let mut out = Vec::with_capacity(legacy_sessions.len());
    for session in legacy_sessions {
        out.extend(parse_session_value(
            &parse_part(session, format)?,
            None,
            None,
            SessionNotes::default(),
            report,
        ));
    }
    Ok(out)
}

/// Whether an object with these keys uses the V1 layout with one `session:<id>` key per
/// session.
pub(super) fn is_v1_export<'k>(mut keys: impl Iterator<Item = &'k str>) -> bool {
    keys.any(|key| key == SESSION_LIST_KEY || key.starts_with(SESSION_KEY_PREFIX))
}

fn parse_v1_sessions(
    root: &RawFields<'_>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let mut out = Vec::new();
    let mut handled: HashSet<&str> = HashSet::new();

    // The list gives the sidebar order and names; messages live in `session:<id>`.
    let list = match root.get(SESSION_LIST_KEY) {
        Some(list) => parse_part(list, format)?,
        None => Value::Null,
    };
    for entry in list.as_array().map(Vec::as_slice).unwrap_or_default() {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            report.skipped += 1;
            report.push_warning("skipped Chatbox session list entry without an id");
            continue;
        };
        if !handled.insert(id) {
            continue;
        }
        let Some(session) = root.get(&format!("{SESSION_KEY_PREFIX}{id}")) else {
            report.skipped += 1;
            report.push_warning(format!(
                "skipped Chatbox session {:?}: it is listed but its messages are not in the export",
                shortened(id)
            ));
            continue;
        };
        let defaults = SessionDefaults {
            id,
            title: entry.get("name").and_then(Value::as_str),
        };
        out.extend(parse_session_value(
            &parse_part(session, format)?,
            Some(defaults),
            None,
            SessionNotes::default(),
            report,
        ));
    }

    for (key, session) in root.iter() {
        if let Some(id) = key.strip_prefix(SESSION_KEY_PREFIX)
            && !handled.contains(id)
        {
            let defaults = SessionDefaults { id, title: None };
            out.extend(parse_session_value(
                &parse_part(session, format)?,
                Some(defaults),
                None,
                SessionNotes::default(),
                report,
            ));
        }
    }
    Ok(out)
}

/// How one file of a backup stores its session.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionLayout {
    /// V3: `sessions/<id>.jsonl` with one record per line.
    Rows,
    /// V2: `sessions/<path>/session.json` with the whole session.
    Whole,
}

/// Parses one session file of a V2 or V3 backup.
///
/// `limits` hold for the whole file. What exceeds them is left out and named, so that
/// one damaged session cannot block the others.
pub(super) fn parse_chatbox_session_file(
    name: &str,
    layout: SessionLayout,
    text: &str,
    limits: &JsonLimits,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let defaults = SessionDefaults {
        id: name,
        title: None,
    };
    if layout == SessionLayout::Whole {
        return match parse_limited(text, limits) {
            Ok((session, _)) => parse_session_value(
                &session,
                Some(defaults),
                None,
                SessionNotes::default(),
                report,
            ),
            Err(reason) => {
                report.skipped += 1;
                report.push_warning(format!(
                    "skipped Chatbox session {:?}: {reason}",
                    shortened(name)
                ));
                None
            }
        };
    }

    let mut session = SessionRecords::default();
    let mut notes = SessionNotes::default();
    let mut limits = *limits;
    let lines = text.lines().map(str::trim).enumerate();
    for (row_index, (line_index, line)) in lines.filter(|(_, line)| !line.is_empty()).enumerate() {
        let record = parse_limited(line, &limits).and_then(|(value, structure)| {
            limits.max_structure = limits.max_structure.saturating_sub(structure);
            match value {
                Value::Object(record) => Ok(record),
                _ => Err("it is not a JSON object".to_owned()),
            }
        });
        match record {
            Ok(record) => session.add(record, None, row_index == 0, &mut notes),
            Err(reason) => notes.add_unreadable_line(line_index + 1, reason),
        }
    }
    let rows = std::mem::take(&mut session.thread_rows);
    parse_session_value(
        &session.into_value(),
        Some(defaults),
        Some(rows),
        notes,
        report,
    )
}

/// Parses `text` and returns how much of the structure limit it used.
fn parse_limited(text: &str, limits: &JsonLimits) -> Result<(Value, usize), String> {
    let structure = check_json_limits(text.as_bytes(), limits)?;
    let value = serde_json::from_str(text).map_err(|err| err.to_string())?;
    Ok((value, structure))
}

/// What could not be imported from one session, reported together with its chat.
#[derive(Default)]
struct SessionNotes {
    unreadable_lines: usize,
    /// Line number and reason of the first one.
    first_unreadable_line: Option<(usize, String)>,
    unreadable_messages: usize,
    messages_without_content: usize,
    unknown_records: usize,
    /// Type of the first unknown record that has one.
    unknown_record_type: Option<String>,
    unmatched_forks: usize,
    repeated_ids: usize,
    missing_parents: usize,
    unlinked_messages: usize,
    alternatives: usize,
}

impl SessionNotes {
    fn add_unreadable_line(&mut self, number: usize, reason: String) {
        self.unreadable_lines += 1;
        self.first_unreadable_line.get_or_insert((number, reason));
    }

    fn add_unknown_record(&mut self, kind: Option<&str>) {
        self.unknown_records += 1;
        if self.unknown_record_type.is_none() {
            self.unknown_record_type = kind.map(shortened);
        }
    }

    fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some((number, reason)) = &self.first_unreadable_line {
            warnings.push(format!(
                "{} unreadable line(s) skipped, the first is line {number}: {reason}",
                self.unreadable_lines
            ));
        }
        if self.unknown_records > 0 {
            let example = self
                .unknown_record_type
                .as_ref()
                .map(|kind| format!(", such as {kind:?}"))
                .unwrap_or_default();
            warnings.push(format!(
                "{} record(s) of an unknown type not imported{example}",
                self.unknown_records
            ));
        }
        let counted = [
            (
                self.unreadable_messages,
                "message(s) without a known role skipped",
            ),
            (
                self.messages_without_content,
                "message(s) skipped, because their text is not in a known field",
            ),
            (
                self.unmatched_forks,
                "Chatbox message fork(s) skipped, because their message is not in the session",
            ),
            (self.repeated_ids, "message(s) with a repeated ID skipped"),
            (
                self.missing_parents,
                "message(s) start a branch of their own, because the message before them is missing",
            ),
            (
                self.unlinked_messages,
                "message(s) imported in the order of the file, because the backup does not say \
                 in a known way what they reply to; alternative answers can stand one after another",
            ),
            (
                self.alternatives,
                "alternative message(s) imported as branches; the last ones are shown, because \
                 the selection made in Chatbox is not read",
            ),
        ];
        warnings.extend(
            counted
                .into_iter()
                .filter(|(count, _)| *count > 0)
                .map(|(count, what)| format!("{count} {what}")),
        );
        warnings
    }
}

/// A thread of a V3 session. Its messages are rows of their own.
struct ThreadRow {
    id: String,
    order: f64,
}

const MESSAGE_ID_KEYS: [&str; 3] = ["id", "uuid", "messageId"];

/// Fields that place a row in its session. A row can hold its message in a nested
/// object and these next to it.
const LINK_KEYS: [&str; 6] = [
    "sessionId",
    "threadId",
    "threadOrder",
    "siblingOrder",
    PARENT_KEYS[0],
    PARENT_KEYS[1],
];
/// Names under which a row can carry the ID of the message before it.
const PARENT_KEYS: [&str; 2] = ["parentId", "parentMessageId"];

/// Names under which a row can state its type.
const KIND_KEYS: [&str; 3] = ["type", "recordType", "kind"];
/// Names under which a row can hold its content in an object of its own.
const WRAPPER_KEYS: [&str; 6] = ["message", "session", "thread", "data", "payload", "value"];
/// Fields that hold the text of a message. A row with one of them is no head or thread.
const TEXT_KEYS: [&str; 5] = ["content", "contentParts", "message", "parts", "text"];
/// Fields that only a message has, besides its text.
const MESSAGE_LINK_KEYS: [&str; 4] = ["siblingOrder", "messageId", PARENT_KEYS[0], PARENT_KEYS[1]];
/// Fields that any row can have.
const PLAIN_KEYS: [&str; 9] = [
    "id",
    "threadId",
    "sessionId",
    "name",
    "title",
    "createdAt",
    "created_at",
    "updatedAt",
    "updated_at",
];

/// The rows of a V3 session that Shale knows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Head,
    Thread,
    Message,
}

impl RowKind {
    /// Recognizes the type that a row states. Case and separators do not matter.
    fn named(kind: &str) -> Option<Self> {
        let kind: String = kind
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        match kind.as_str() {
            // Sessions themselves have the type `chat` or `picture`.
            "chat" | "conversation" | "head" | "header" | "picture" | "session" | "sessionhead"
            | "sessionheader" => Some(Self::Head),
            "thread" | "sessionthread" => Some(Self::Thread),
            "message" | "chatmessage" | "sessionmessage" | "threadmessage" => Some(Self::Message),
            _ => None,
        }
    }
}

/// Accumulates the JSONL records of one session into a single session object.
#[derive(Default)]
struct SessionRecords {
    fields: Map<String, Value>,
    has_head: bool,
    messages: Vec<Value>,
    threads: Vec<Value>,
    thread_rows: Vec<ThreadRow>,
    forks: Map<String, Value>,
}

impl SessionRecords {
    /// Adds one record if it is a message, a thread, or the head row, and counts it as
    /// unknown otherwise.
    ///
    /// `outer_kind` is the type of the record that wrapped it, and `is_first` says
    /// whether it is the first one of the file.
    fn add(
        &mut self,
        mut record: Map<String, Value>,
        outer_kind: Option<String>,
        is_first: bool,
        notes: &mut SessionNotes,
    ) {
        if record.get("role").is_some_and(Value::is_string) {
            let has_known_content = ["content", "contentParts", "files", "pictures"]
                .iter()
                .any(|key| record.contains_key(*key));
            notes.messages_without_content += usize::from(!has_known_content);
            self.messages.push(Value::Object(record));
            return;
        }
        let stated_kind = outer_kind.or_else(|| extract_str(&record, &KIND_KEYS));
        let has_messages = record.get("messages").is_some_and(Value::is_array);
        let holds_session = has_messages
            || record.get("threads").is_some_and(Value::is_array)
            || record.get("messageForksHash").is_some_and(Value::is_object);

        if !holds_session
            && let Some(wrapper) = wrapper_of(&record)
            && let Some(Value::Object(mut inner)) = record.remove(wrapper)
        {
            for key in LINK_KEYS {
                if !inner.contains_key(key)
                    && let Some(value) = record.remove(key)
                {
                    inner.insert(key.to_owned(), value);
                }
            }
            // The inner object is one level shallower, so this recursion is
            // bounded by the JSON depth limit checked before parsing.
            let names_its_kind = matches!(wrapper, "message" | "session" | "thread");
            let kind = stated_kind.or_else(|| names_its_kind.then(|| wrapper.to_owned()));
            self.add(inner, kind, is_first, notes);
            return;
        }

        let has_text = TEXT_KEYS.iter().any(|key| record.contains_key(*key));
        let has_message_link = MESSAGE_LINK_KEYS
            .iter()
            .any(|key| record.contains_key(*key));
        let is_plain = record
            .iter()
            .all(|(key, value)| is_plain_field(key, value, stated_kind.is_some()));
        let has_name = extract_str(&record, &["name", "title"]).is_some();
        let kind = match &stated_kind {
            Some(stated) => RowKind::named(stated),
            None if record.contains_key("threadOrder") => Some(RowKind::Thread),
            None => (is_first && has_name && !has_message_link && !record.contains_key("threadId"))
                .then_some(RowKind::Head),
        };
        match kind {
            // Has no role, so it is counted as unreadable when the messages are parsed.
            Some(RowKind::Message) if !holds_session => self.messages.push(Value::Object(record)),
            Some(RowKind::Thread) if has_messages => self.threads.push(Value::Object(record)),
            Some(RowKind::Thread) if is_plain => match extract_str(&record, &["threadId", "id"]) {
                Some(id) => {
                    let order = order_of(&record, "threadOrder");
                    self.thread_rows.push(ThreadRow { id, order });
                }
                None => notes.add_unknown_record(stated_kind.as_deref()),
            },
            // Lists of messages are used wherever they are.
            _ if holds_session => self.add_session_fields(record),
            Some(RowKind::Head) if !self.has_head && !has_text => self.add_session_fields(record),
            _ => notes.add_unknown_record(stated_kind.as_deref()),
        }
    }

    fn add_session_fields(&mut self, record: Map<String, Value>) {
        self.has_head |= extract_str(&record, &["id", "name", "title"]).is_some();
        for (key, value) in record {
            match (key.as_str(), value) {
                ("messages", Value::Array(messages)) => self.messages.extend(messages),
                ("threads", Value::Array(threads)) => self.threads.extend(threads),
                ("messageForksHash", Value::Object(forks)) => self.forks.extend(forks),
                // Per-session settings are not imported.
                ("settings", _) => {}
                // The head row comes first. A later record must not rename the chat or
                // change its ID, which would import it a second time.
                (_, value) => {
                    self.fields.entry(key).or_insert(value);
                }
            }
        }
    }

    fn into_value(mut self) -> Value {
        self.fields
            .insert("messages".to_owned(), Value::Array(self.messages));
        self.fields
            .insert("threads".to_owned(), Value::Array(self.threads));
        self.fields
            .insert("messageForksHash".to_owned(), Value::Object(self.forks));
        Value::Object(self.fields)
    }
}

/// Finds the object that holds the content of `record`, a message before anything else.
///
/// An object without a message is used only if nothing next to it would be lost.
fn wrapper_of(record: &Map<String, Value>) -> Option<&'static str> {
    let states_kind = extract_str(record, &KIND_KEYS).is_some();
    let inner = |key: &str| record.get(key).and_then(Value::as_object);
    let holds_message =
        |key: &str| inner(key).is_some_and(|inner| inner.get("role").is_some_and(Value::is_string));
    let holds_other = |key: &str| {
        inner(key).is_some_and(|inner| {
            ["messages", "name", "id"]
                .iter()
                .any(|field| inner.contains_key(*field))
        }) && record.iter().all(|(other, value)| {
            other == key || other == "settings" || is_plain_field(other, value, states_kind)
        })
    };
    WRAPPER_KEYS
        .into_iter()
        .find(|key| holds_message(key))
        .or_else(|| WRAPPER_KEYS.into_iter().find(|key| holds_other(key)))
}

/// Whether a field cannot belong to a message, so that a row can be used as a thread.
/// Links and unknown texts are allowed only in a row that states its type.
fn is_plain_field(key: &str, value: &Value, states_kind: bool) -> bool {
    if TEXT_KEYS.contains(&key) {
        return false;
    }
    if PLAIN_KEYS.contains(&key) || KIND_KEYS.contains(&key) {
        return true;
    }
    match value {
        Value::Array(_) | Value::Object(_) => false,
        _ if MESSAGE_LINK_KEYS.contains(&key) => states_kind,
        Value::String(_) => states_kind,
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
    }
}

/// Sort key of a row. Rows without one keep their place in the file.
fn order_of(record: &Map<String, Value>, key: &str) -> f64 {
    record.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Values known from outside the session object, used when it does not carry its own.
struct SessionDefaults<'a> {
    id: &'a str,
    title: Option<&'a str>,
}

/// Converts one session object. `rows` is set for V3, where the messages can carry links
/// to each other and to the given threads.
fn parse_session_value(
    session: &Value,
    defaults: Option<SessionDefaults<'_>>,
    rows: Option<Vec<ThreadRow>>,
    mut notes: SessionNotes,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let Some(sobj) = session.as_object() else {
        report.skipped += 1;
        report.push_warning("skipped malformed Chatbox session entry");
        return None;
    };

    let source_id = extract_str(sobj, &["id", "uuid", "sessionId"])
        .or_else(|| defaults.as_ref().map(|d| d.id.to_owned()));
    let title = extract_str(sobj, &["name", "title"])
        .or_else(|| defaults.and_then(|d| d.title).map(str::to_owned));
    let created_at = parse_timestamp(sobj.get("createdAt").or_else(|| sobj.get("created_at")));
    let updated_at = parse_timestamp(sobj.get("updatedAt").or_else(|| sobj.get("updated_at")));

    let Some(raw_msgs) = sobj.get("messages").and_then(Value::as_array) else {
        report.skipped += 1;
        report.push_warning(format!(
            "skipped Chatbox session {:?}: it has no list of messages",
            shortened(title.or(source_id).as_deref().unwrap_or("Untitled"))
        ));
        return None;
    };

    let threads: Vec<Vec<ParsedMessage>> = sobj
        .get("threads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|thread| thread.get("messages").and_then(Value::as_array))
        .map(|raw| parse_messages(raw, &mut notes))
        .filter(|parsed| !parsed.is_empty())
        .collect();
    let forks = sobj
        .get("messageForksHash")
        .and_then(Value::as_object)
        .filter(|forks| !forks.is_empty());

    let linked_rows = rows.filter(|_| raw_msgs.iter().any(is_linked));
    let body = if let Some(thread_rows) = linked_rows {
        let active_thread = extract_str(sobj, &["activeThreadId"]);
        let mut graph = SessionGraph::default();
        for thread in threads {
            graph.append_chain(None, thread);
        }
        let active_leaf_source_id =
            graph.append_rows(raw_msgs, thread_rows, active_thread, &mut notes);
        graph.finish(forks, active_leaf_source_id, &mut notes)
    } else {
        let messages = parse_messages(raw_msgs, &mut notes);
        if threads.is_empty() && forks.is_none() {
            ParsedBody::Linear(messages)
        } else {
            SessionGraph::build(messages, threads, forks, &mut notes)
        }
    };
    Some(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body,
        warnings: notes.warnings(),
    })
}

/// Whether a message row says where it belongs.
fn is_linked(raw: &Value) -> bool {
    ["threadId", "siblingOrder"]
        .iter()
        .chain(&PARENT_KEYS)
        .any(|key| raw.get(*key).is_some())
}

fn parse_messages(raw_msgs: &[Value], notes: &mut SessionNotes) -> Vec<ParsedMessage> {
    raw_msgs
        .iter()
        .filter_map(|raw| parse_message(raw, notes))
        .collect()
}

fn parse_message(raw: &Value, notes: &mut SessionNotes) -> Option<ParsedMessage> {
    let role = raw.get("role").and_then(Value::as_str).and_then(parse_role);
    let (Some(mobj), Some(role)) = (raw.as_object(), role) else {
        notes.unreadable_messages += 1;
        return None;
    };

    let (text_parts, mut media) =
        split_media_parts(mobj.get("contentParts").or_else(|| mobj.get("content")));
    let (mut content, mut reasoning) = extract_content_and_reasoning(text_parts.as_deref());
    if content.trim().is_empty()
        && let Some(c) = mobj.get("content").and_then(Value::as_str)
    {
        content = c.to_owned();
    }
    if reasoning.is_none() {
        reasoning = extract_str(
            mobj,
            &["reasoningContent", "reasoning_content", "reasoning"],
        );
    }
    let (content, reasoning) = separate_inline_reasoning(role, content, reasoning);

    let source_id = extract_str(mobj, &MESSAGE_ID_KEYS);
    media.extend(listed_media(mobj, &["files", "pictures"]));
    let attachments =
        media_attachments("chatbox", source_id.as_deref().unwrap_or(&content), &media);

    let model_id = if role == Role::Assistant {
        extract_model_name(mobj.get("model"))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        mobj.get("timestamp")
            .or_else(|| mobj.get("createdAt"))
            .or_else(|| mobj.get("created_at")),
    );

    Some(ParsedMessage {
        source_id,
        role,
        content: placeholder_if_empty(content, &attachments),
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments,
    })
}

/// Builds one branching tree from the current messages, archived threads, and forks.
#[derive(Default)]
struct SessionGraph {
    nodes: Vec<ParsedGraphNode>,
    index_by_id: HashMap<String, usize>,
    /// Number that the next derived ID tries first.
    next_suffix: usize,
}

impl SessionGraph {
    fn build(
        messages: Vec<ParsedMessage>,
        threads: Vec<Vec<ParsedMessage>>,
        forks: Option<&Map<String, Value>>,
        notes: &mut SessionNotes,
    ) -> ParsedBody {
        let mut graph = Self::default();
        // Archived threads precede the current one, so they become earlier roots.
        let mut last_thread_leaf = None;
        for thread in threads {
            last_thread_leaf = graph.append_chain(None, thread).last().cloned();
        }
        let active_leaf_source_id = graph
            .append_chain(None, messages)
            .last()
            .cloned()
            .or(last_thread_leaf);
        graph.finish(forks, active_leaf_source_id, notes)
    }

    fn finish(
        mut self,
        forks: Option<&Map<String, Value>>,
        active_leaf_source_id: Option<String>,
        notes: &mut SessionNotes,
    ) -> ParsedBody {
        if let Some(forks) = forks {
            self.attach_forks(forks, notes);
        }
        ParsedBody::Graph {
            nodes: self.nodes,
            active_leaf_source_id,
        }
    }

    /// Adds V3 message rows below the messages that they name, and returns the message
    /// that ends the open branch of the active thread.
    fn append_rows(
        &mut self,
        raw_msgs: &[Value],
        mut thread_rows: Vec<ThreadRow>,
        active_thread: Option<String>,
        notes: &mut SessionNotes,
    ) -> Option<String> {
        struct Row {
            thread: usize,
            order: f64,
            node_id: String,
            parent: Option<String>,
            message: Option<ParsedMessage>,
        }

        // Threads that have no row of their own follow in the order of the file. The
        // current thread is the last one, as in Chatbox.
        thread_rows.sort_by(|a, b| a.order.total_cmp(&b.order));
        let mut thread_index: HashMap<String, usize> = HashMap::new();
        for thread in thread_rows {
            let next = thread_index.len();
            thread_index.entry(thread.id).or_insert(next);
        }

        let mut rows: Vec<Row> = Vec::with_capacity(raw_msgs.len());
        let mut linked_threads: HashSet<usize> = HashSet::new();
        let mut row_ids: HashSet<String> = HashSet::with_capacity(raw_msgs.len());
        for raw in raw_msgs {
            // A row that cannot be read still connects the messages around it.
            let message = parse_message(raw, notes);
            let Some(record) = raw.as_object() else {
                continue;
            };
            let node_id = match extract_str(record, &MESSAGE_ID_KEYS) {
                Some(id) => id,
                None if message.is_none() => continue,
                None => self.unused_id("message"),
            };
            if self.index_by_id.contains_key(&node_id) || !row_ids.insert(node_id.clone()) {
                notes.repeated_ids += 1;
                continue;
            }
            let next = thread_index.len();
            let thread_id = extract_str(record, &["threadId"]).unwrap_or_default();
            let thread = *thread_index.entry(thread_id).or_insert(next);
            // The first message can have an empty link or none.
            if PARENT_KEYS.iter().any(|key| record.contains_key(*key)) {
                linked_threads.insert(thread);
            }
            rows.push(Row {
                thread,
                order: order_of(record, "siblingOrder"),
                parent: extract_str(record, &PARENT_KEYS),
                node_id,
                message,
            });
        }

        // Without links, the order of the file is all there is.
        let mut previous: HashMap<usize, String> = HashMap::new();
        for row in &mut rows {
            if linked_threads.contains(&row.thread) {
                if row
                    .parent
                    .as_ref()
                    .is_some_and(|p| !row_ids.contains(p) && !self.index_by_id.contains_key(p))
                {
                    row.parent = None;
                    notes.missing_parents += 1;
                }
            } else {
                row.parent = previous.insert(row.thread, row.node_id.clone());
                notes.unlinked_messages += usize::from(row.parent.is_some());
            }
        }

        rows.sort_by(|a, b| {
            let a_order = if linked_threads.contains(&a.thread) {
                a.order
            } else {
                0.0
            };
            let b_order = if linked_threads.contains(&b.thread) {
                b.order
            } else {
                0.0
            };
            a.thread.cmp(&b.thread).then(a_order.total_cmp(&b_order))
        });
        let active_thread = active_thread
            .and_then(|id| thread_index.get(&id).copied())
            .filter(|thread| rows.iter().any(|row| row.thread == *thread))
            .or_else(|| rows.last().map(|row| row.thread));
        let mut open_message: Option<usize> = None;
        let mut threads_with_start: HashSet<usize> = HashSet::new();
        let first_index = self.nodes.len();
        for row in rows {
            let index = self.nodes.len();
            if row.parent.is_none() {
                notes.alternatives += usize::from(!threads_with_start.insert(row.thread));
                if active_thread == Some(row.thread) {
                    open_message = Some(index);
                }
            }
            self.index_by_id.insert(row.node_id.clone(), index);
            self.nodes.push(ParsedGraphNode {
                source_id: row.node_id,
                parent_source_id: row.parent,
                children_order: Vec::new(),
                message: row.message,
            });
        }
        for index in first_index..self.nodes.len() {
            let parent = self.nodes[index].parent_source_id.as_ref();
            if let Some(&parent_index) = parent.and_then(|p| self.index_by_id.get(p)) {
                let child = self.nodes[index].source_id.clone();
                let siblings = &mut self.nodes[parent_index].children_order;
                notes.alternatives += usize::from(!siblings.is_empty());
                siblings.push(child);
            }
        }

        // A thread can also continue one that came before it, and then has no first message.
        let mut open = open_message.or_else(|| self.nodes.len().checked_sub(1))?;
        // Messages of a damaged file can point at each other in a circle.
        for _ in 0..self.nodes.len() {
            let last_reply = self.nodes[open].children_order.last();
            let Some(&child) = last_reply.and_then(|id| self.index_by_id.get(id)) else {
                break;
            };
            open = child;
        }
        Some(self.nodes[open].source_id.clone())
    }

    /// Adds `messages` as a chain below `parent` and returns the node IDs of the chain.
    ///
    /// A message that already exists under the same parent is shared, not duplicated,
    /// because a fork list or thread may repeat messages of the current path.
    fn append_chain(
        &mut self,
        parent: Option<String>,
        messages: Vec<ParsedMessage>,
    ) -> Vec<String> {
        let mut parent = parent;
        let mut chain = Vec::with_capacity(messages.len());
        for message in messages {
            let node_id = match message.source_id.as_deref() {
                Some(id) => match self.index_by_id.get(id) {
                    None => id.to_owned(),
                    Some(&existing) if self.is_same(existing, parent.as_deref(), &message) => {
                        parent = Some(id.to_owned());
                        chain.push(id.to_owned());
                        continue;
                    }
                    Some(_) => self.unused_id(id),
                },
                None => self.unused_id("message"),
            };
            self.index_by_id.insert(node_id.clone(), self.nodes.len());
            if let Some(&parent_index) = parent.as_ref().and_then(|p| self.index_by_id.get(p)) {
                self.nodes[parent_index]
                    .children_order
                    .push(node_id.clone());
            }
            self.nodes.push(ParsedGraphNode {
                source_id: node_id.clone(),
                parent_source_id: parent.replace(node_id.clone()),
                children_order: Vec::new(),
                message: Some(message),
            });
            chain.push(node_id);
        }
        chain
    }

    fn is_same(&self, index: usize, parent: Option<&str>, message: &ParsedMessage) -> bool {
        let node = &self.nodes[index];
        node.parent_source_id.as_deref() == parent
            && node
                .message
                .as_ref()
                .is_some_and(|m| m.role == message.role && m.content == message.content)
    }

    /// Derives a node ID for messages whose own ID is missing or already taken.
    fn unused_id(&mut self, base: &str) -> String {
        // The number only moves forward, so IDs that look like derived ones cannot make
        // every call search again from the start.
        loop {
            let candidate = format!("{base}#{}", self.next_suffix);
            self.next_suffix += 1;
            if !self.index_by_id.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    /// Attaches every `messageForksHash` alternative, including forks inside forks.
    fn attach_forks(&mut self, forks: &Map<String, Value>, notes: &mut SessionNotes) {
        let mut pending: VecDeque<String> = self
            .nodes
            .iter()
            .map(|node| node.source_id.clone())
            .filter(|id| forks.contains_key(id))
            .collect();
        let mut handled: HashSet<String> = HashSet::new();
        while let Some(pivot) = pending.pop_front() {
            if !handled.insert(pivot.clone()) {
                continue;
            }
            let lists = forks
                .get(&pivot)
                .and_then(|fork| fork.get("lists"))
                .and_then(Value::as_array);
            for id in self.attach_fork_lists(&pivot, lists.into_iter().flatten(), notes) {
                if forks.contains_key(&id) {
                    pending.push_back(id);
                }
            }
        }
        notes.unmatched_forks += forks.keys().filter(|key| !handled.contains(*key)).count();
    }

    /// Adds the alternatives stored for one pivot message and returns their node IDs.
    ///
    /// The current branch is already in the graph, so it stays the first sibling and
    /// the alternatives follow in stored order.
    fn attach_fork_lists<'v>(
        &mut self,
        pivot: &str,
        lists: impl Iterator<Item = &'v Value>,
        notes: &mut SessionNotes,
    ) -> Vec<String> {
        let Some(&pivot_index) = self.index_by_id.get(pivot) else {
            return Vec::new();
        };
        let pivot_role = self.nodes[pivot_index].message.as_ref().map(|m| m.role);
        let pivot_parent = self.nodes[pivot_index].parent_source_id.clone();

        let mut added = Vec::new();
        for list in lists {
            let raw = list.get("messages").and_then(Value::as_array);
            let messages = parse_messages(raw.map(Vec::as_slice).unwrap_or_default(), notes);
            // The list currently shown can be stored empty: its messages are the
            // session messages.
            let Some(first) = messages.first() else {
                continue;
            };
            // Alternatives either replace the pivot (a regenerated answer or an edited
            // question has the pivot's role) or continue after it (the reply to it).
            // Attaching a reply beside the question it answers would lose its context.
            let parent = if pivot_role == Some(first.role) {
                pivot_parent.clone()
            } else {
                Some(pivot.to_owned())
            };
            added.extend(self.append_chain(parent, messages));
        }
        added
    }
}
