//! Parser for Chatbox exports: V1 JSON, V3 per-session JSONL files, and the legacy
//! `chat-sessions` array.
//!
//! Only session records are read. Settings, which may hold API keys, are ignored.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Map, Value};
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::attachments::{
    listed_media, media_attachments, placeholder_if_empty, split_media_parts,
};
use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, extract_content_and_reasoning,
    extract_model_name, extract_str, infer_provider, parse_role, parse_timestamp,
};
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
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;

    // Note: Intentionally ignore any `settings` section so API keys are never touched.
    let legacy_sessions: &[Value] = match &root {
        Value::Object(obj) => {
            if is_v1_export(obj) {
                return Ok(parse_v1_sessions(obj, report));
            }
            obj.get("chat-sessions")
                .or_else(|| obj.get("chatSessions"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .ok_or_else(|| {
                    StoreError::Import(
                        "Chatbox export has no `chat-sessions-list`, `session:<id>`, or \
                         `chat-sessions` data"
                            .to_owned(),
                    )
                })?
        }
        Value::Array(arr) => arr.as_slice(),
        _ => {
            return Err(StoreError::Import(
                "Chatbox export must be a JSON object or array".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(legacy_sessions.len());
    for session in legacy_sessions {
        out.extend(parse_session_value(session, None, report));
    }
    Ok(out)
}

/// Whether a top-level object uses the V1 layout with one `session:<id>` key per session.
pub(super) fn is_v1_export(obj: &Map<String, Value>) -> bool {
    obj.contains_key(SESSION_LIST_KEY) || obj.keys().any(|key| key.starts_with(SESSION_KEY_PREFIX))
}

fn parse_v1_sessions(
    root: &Map<String, Value>,
    report: &mut ImportReport,
) -> Vec<ParsedConversation> {
    let mut out = Vec::new();
    let mut handled: HashSet<&str> = HashSet::new();

    // The list gives the sidebar order and names; messages live in `session:<id>`.
    let listed = root
        .get(SESSION_LIST_KEY)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for entry in listed {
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
                "skipped Chatbox session {id:?}: it is listed but its messages are not in the export"
            ));
            continue;
        };
        let defaults = SessionDefaults {
            id,
            title: entry.get("name").and_then(Value::as_str),
        };
        out.extend(parse_session_value(session, Some(defaults), report));
    }

    for (key, session) in root {
        if let Some(id) = key.strip_prefix(SESSION_KEY_PREFIX)
            && !handled.contains(id)
        {
            let defaults = SessionDefaults { id, title: None };
            out.extend(parse_session_value(session, Some(defaults), report));
        }
    }
    out
}

/// Parses one V3 `sessions/<id>.jsonl` file.
///
/// Each line may hold the session record, a single message, or an object that wraps
/// either one, so the parser tells records apart by their fields and not by position.
pub(super) fn parse_chatbox_session_file(
    file_stem: &str,
    text: &str,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let mut session = SessionRecords::default();
    for (line_index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(record)) => session.add(record),
            Ok(_) => report.push_warning(format!(
                "skipped non-object line {} of Chatbox session {file_stem:?}",
                line_index + 1
            )),
            Err(err) => report.push_warning(format!(
                "skipped malformed line {} of Chatbox session {file_stem:?}: {err}",
                line_index + 1
            )),
        }
    }
    let defaults = SessionDefaults {
        id: file_stem,
        title: None,
    };
    parse_session_value(&session.into_value(), Some(defaults), report)
}

/// Accumulates the JSONL records of one session into a single session object.
#[derive(Default)]
struct SessionRecords {
    fields: Map<String, Value>,
    messages: Vec<Value>,
    threads: Vec<Value>,
    forks: Map<String, Value>,
}

impl SessionRecords {
    fn add(&mut self, mut record: Map<String, Value>) {
        if record.get("role").is_some_and(Value::is_string) {
            self.messages.push(Value::Object(record));
            return;
        }
        for wrapper in ["message", "session", "data", "payload", "value"] {
            if let Some(Value::Object(inner)) = record.get_mut(wrapper)
                && (inner.contains_key("role")
                    || inner.contains_key("messages")
                    || inner.contains_key("name"))
            {
                // The inner object is one level shallower, so this recursion is
                // bounded by the JSON depth limit checked before parsing.
                let inner = std::mem::take(inner);
                self.add(inner);
                return;
            }
        }
        let is_thread = record
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("thread"));
        if is_thread && record.contains_key("messages") {
            self.threads.push(Value::Object(record));
            return;
        }
        for (key, value) in record {
            match (key.as_str(), value) {
                ("messages", Value::Array(messages)) => self.messages.extend(messages),
                ("threads", Value::Array(threads)) => self.threads.extend(threads),
                ("messageForksHash", Value::Object(forks)) => self.forks.extend(forks),
                // Per-session settings are not imported.
                ("settings", _) => {}
                (_, value) => {
                    self.fields.insert(key, value);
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

/// Values known from outside the session object, used when it does not carry its own.
struct SessionDefaults<'a> {
    id: &'a str,
    title: Option<&'a str>,
}

fn parse_session_value(
    session: &Value,
    defaults: Option<SessionDefaults<'_>>,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let Some(sobj) = session.as_object() else {
        report.skipped += 1;
        report.push_warning("skipped malformed Chatbox session entry");
        return None;
    };

    let source_id =
        extract_str(sobj, &["id", "uuid"]).or_else(|| defaults.as_ref().map(|d| d.id.to_owned()));
    let title = extract_str(sobj, &["name", "title"])
        .or_else(|| defaults.and_then(|d| d.title).map(str::to_owned));
    let created_at = parse_timestamp(sobj.get("createdAt").or_else(|| sobj.get("created_at")));
    let updated_at = parse_timestamp(sobj.get("updatedAt").or_else(|| sobj.get("updated_at")));

    let Some(raw_msgs) = sobj.get("messages").and_then(Value::as_array) else {
        report.skipped += 1;
        report.push_warning("skipped Chatbox session missing messages array");
        return None;
    };
    let messages = parse_messages(raw_msgs, report);

    let threads: Vec<Vec<ParsedMessage>> = sobj
        .get("threads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|thread| thread.get("messages").and_then(Value::as_array))
        .map(|raw| parse_messages(raw, report))
        .filter(|parsed| !parsed.is_empty())
        .collect();
    let forks = sobj
        .get("messageForksHash")
        .and_then(Value::as_object)
        .filter(|forks| !forks.is_empty());

    let body = if threads.is_empty() && forks.is_none() {
        ParsedBody::Linear(messages)
    } else {
        SessionGraph::build(messages, threads, forks, report)
    };
    Some(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body,
    })
}

fn parse_messages(raw_msgs: &[Value], report: &mut ImportReport) -> Vec<ParsedMessage> {
    raw_msgs
        .iter()
        .filter_map(|raw| parse_message(raw, report))
        .collect()
}

fn parse_message(raw: &Value, report: &mut ImportReport) -> Option<ParsedMessage> {
    let Some(mobj) = raw.as_object() else {
        report.push_warning("skipped malformed message in Chatbox session");
        return None;
    };
    let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Chatbox message with unknown role {role_raw:?}"
        ));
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

    let source_id = extract_str(mobj, &["id", "uuid"]);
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
}

impl SessionGraph {
    fn build(
        messages: Vec<ParsedMessage>,
        threads: Vec<Vec<ParsedMessage>>,
        forks: Option<&Map<String, Value>>,
        report: &mut ImportReport,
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
        if let Some(forks) = forks {
            graph.attach_forks(forks, report);
        }
        ParsedBody::Graph {
            nodes: graph.nodes,
            active_leaf_source_id,
        }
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
    fn unused_id(&self, base: &str) -> String {
        // The node count grows with every insertion, so the first try is normally free.
        let mut suffix = self.nodes.len();
        loop {
            let candidate = format!("{base}#{suffix}");
            if !self.index_by_id.contains_key(&candidate) {
                return candidate;
            }
            suffix += 1;
        }
    }

    /// Attaches every `messageForksHash` alternative, including forks inside forks.
    fn attach_forks(&mut self, forks: &Map<String, Value>, report: &mut ImportReport) {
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
            for id in self.attach_fork_lists(&pivot, lists.into_iter().flatten(), report) {
                if forks.contains_key(&id) {
                    pending.push_back(id);
                }
            }
        }
        let unmatched = forks.keys().filter(|key| !handled.contains(*key)).count();
        if unmatched > 0 {
            report.push_warning(format!(
                "skipped {unmatched} Chatbox message fork(s) whose message is not in the session"
            ));
        }
    }

    /// Adds the alternatives stored for one pivot message and returns their node IDs.
    ///
    /// The current branch is already in the graph, so it stays the first sibling and
    /// the alternatives follow in stored order.
    fn attach_fork_lists<'v>(
        &mut self,
        pivot: &str,
        lists: impl Iterator<Item = &'v Value>,
        report: &mut ImportReport,
    ) -> Vec<String> {
        let Some(&pivot_index) = self.index_by_id.get(pivot) else {
            return Vec::new();
        };
        let pivot_role = self.nodes[pivot_index].message.as_ref().map(|m| m.role);
        let pivot_parent = self.nodes[pivot_index].parent_source_id.clone();

        let mut added = Vec::new();
        for list in lists {
            let raw = list.get("messages").and_then(Value::as_array);
            let messages = parse_messages(raw.map(Vec::as_slice).unwrap_or_default(), report);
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
