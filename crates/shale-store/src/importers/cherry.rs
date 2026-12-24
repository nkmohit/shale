//! Parser for Cherry Studio `indexedDB` backups and flat `topics`/`conversations` exports.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::Value;
use serde_json::value::RawValue;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::attachments::{
    is_media_part, listed_media, media_attachments, placeholder_if_empty, split_media_parts,
};
use super::common::{
    JsonLimits, ParsedBody, ParsedConversation, ParsedMessage, check_json_limits,
    extract_content_and_reasoning, extract_model_name, extract_str, infer_provider, parse_role,
    parse_timestamp,
};
use super::raw_json::{RawFields, list_items, object_fields, parse_part, parse_root};
use super::reasoning::separate_inline_reasoning;
use super::types::{ImportReport, ImportSourceFormat, MAX_IMPORT_JSON_DEPTH};

/// Rows of the `message_blocks` table. They stay text until a message refers to them.
#[derive(Default)]
struct BlockIndex<'a> {
    by_id: HashMap<String, &'a RawValue>,
    by_message: HashMap<String, Vec<&'a RawValue>>,
}

pub(super) fn parse_cherry_studio(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let root = parse_root(text, format)?;
    let Some(root) = object_fields(root, format)? else {
        return Err(StoreError::Import(
            "Cherry Studio export must be a JSON object".to_owned(),
        ));
    };

    // Optional topic titles recovered from localStorage redux snapshot (best-effort).
    let ls_topic_names = extract_cherry_localstorage_topic_names(&root, format)?;

    if let Some(idb) = root.get("indexedDB").or_else(|| root.get("indexeddb"))
        && let Some(tables) = object_fields(idb, format)?
    {
        return parse_cherry_indexeddb(&tables, &ls_topic_names, report);
    }

    let list = match root.get("topics").or_else(|| root.get("conversations")) {
        Some(list) => list_items(list, format)?,
        None => None,
    };
    let list = list.ok_or_else(|| {
        StoreError::Import(
            "Cherry Studio export missing `indexedDB`, `topics`, or `conversations`".to_owned(),
        )
    })?;

    let no_blocks = BlockIndex::default();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let item = parse_part(item, format)?;
        if let Some(conv) =
            parse_cherry_topic_entry(&item, None, &no_blocks, &ls_topic_names, report)?
        {
            out.push(conv);
        } else {
            report.skipped += 1;
        }
    }
    Ok(out)
}

/// Indexes the optional `message_blocks` table by block ID and by `messageId`.
fn index_cherry_blocks<'a>(
    table: &'a RawValue,
    format: ImportSourceFormat,
) -> StoreResult<BlockIndex<'a>> {
    let mut index = BlockIndex::default();
    let message_id = |block: &Value| {
        block
            .as_object()
            .and_then(|fields| extract_str(fields, &["messageId", "message_id"]))
    };
    if let Some(blocks) = list_items(table, format)? {
        for raw in blocks {
            let block = parse_part(raw, format)?;
            if let Some(id) = block.as_object().and_then(|b| extract_str(b, &["id"])) {
                index.by_id.insert(id, raw);
            }
            if let Some(id) = message_id(&block) {
                index.by_message.entry(id).or_default().push(raw);
            }
        }
    } else if let Some(blocks) = object_fields(table, format)? {
        for (key, raw) in blocks.iter() {
            index.by_id.insert(key.to_owned(), raw);
            if let Some(id) = message_id(&parse_part(raw, format)?) {
                index.by_message.entry(id).or_default().push(raw);
            }
        }
    }
    Ok(index)
}

fn parse_cherry_indexeddb(
    tables: &RawFields<'_>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let blocks = match tables.get("message_blocks") {
        Some(table) => index_cherry_blocks(table, format)?,
        None => BlockIndex::default(),
    };

    // Group separate `indexedDB.messages` records by topicId if present.
    let mut messages_by_topic: HashMap<String, Vec<&RawValue>> = HashMap::new();
    let mut topic_order_from_messages: Vec<String> = Vec::new();
    if let Some(table) = tables.get("messages") {
        if let Some(messages) = list_items(table, format)? {
            for raw in messages {
                if let Some(message) = parse_part(raw, format)?.as_object() {
                    let tid = extract_str(message, &["topicId", "topic_id", "conversationId"])
                        .unwrap_or_else(|| "default-topic".to_owned());
                    if !messages_by_topic.contains_key(&tid) {
                        topic_order_from_messages.push(tid.clone());
                    }
                    messages_by_topic.entry(tid).or_default().push(raw);
                }
            }
        } else if let Some(topics) = object_fields(table, format)? {
            for (tid, list) in topics.iter() {
                if let Some(messages) = list_items(list, format)? {
                    topic_order_from_messages.push(tid.to_owned());
                    messages_by_topic.insert(tid.to_owned(), messages);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut handled_topics: HashSet<String> = HashSet::new();

    if let Some(table) = tables.get("topics") {
        let topic_items: Vec<&RawValue> = if let Some(items) = list_items(table, format)? {
            items
        } else if let Some(topics) = object_fields(table, format)? {
            topics.iter().map(|(_, raw)| raw).collect()
        } else {
            Vec::new()
        };
        for item in topic_items {
            let item = parse_part(item, format)?;
            let tid = item
                .as_object()
                .and_then(|o| extract_str(o, &["id", "topicId"]));
            let extra_msgs = tid
                .as_deref()
                .and_then(|id| messages_by_topic.get(id))
                .map(Vec::as_slice);
            if let Some(ref id) = tid {
                handled_topics.insert(id.clone());
            }
            if let Some(conv) =
                parse_cherry_topic_entry(&item, extra_msgs, &blocks, ls_topic_names, report)?
            {
                out.push(conv);
            } else {
                report.skipped += 1;
            }
        }
    }

    // Any topics present only in `indexedDB.messages` (without a `topics` row).
    for tid in topic_order_from_messages {
        if handled_topics.contains(&tid) {
            continue;
        }
        if let Some(msgs) = messages_by_topic.get(&tid) {
            let mut parsed_msgs = Vec::with_capacity(msgs.len());
            for raw in msgs {
                let message = parse_part(raw, format)?;
                parsed_msgs.extend(parse_cherry_message(&message, &blocks, report)?);
            }
            let title = ls_topic_names.get(&tid).cloned();
            out.push(ParsedConversation {
                source_id: Some(tid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(parsed_msgs),
                warnings: Vec::new(),
            });
        }
    }

    Ok(out)
}

fn parse_cherry_topic_entry(
    item: &Value,
    extra_msgs: Option<&[&RawValue]>,
    blocks: &BlockIndex<'_>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> StoreResult<Option<ParsedConversation>> {
    let Some(obj) = item.as_object() else {
        report.push_warning("skipped malformed Cherry Studio topic entry");
        return Ok(None);
    };
    let source_id = extract_str(obj, &["id", "topicId", "uuid"]);
    let title = extract_str(obj, &["name", "title"]).or_else(|| {
        source_id
            .as_deref()
            .and_then(|id| ls_topic_names.get(id).cloned())
    });
    let created_at = parse_timestamp(obj.get("createdAt").or_else(|| obj.get("created_at")));
    let updated_at = parse_timestamp(obj.get("updatedAt").or_else(|| obj.get("updated_at")));

    let embedded = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut parsed_msgs = Vec::new();
    if embedded.is_empty() {
        for raw in extra_msgs.unwrap_or_default() {
            let message = parse_part(raw, report.format)?;
            parsed_msgs.extend(parse_cherry_message(&message, blocks, report)?);
        }
    } else {
        for message in embedded {
            parsed_msgs.extend(parse_cherry_message(message, blocks, report)?);
        }
    }
    Ok(Some(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
        warnings: Vec::new(),
    }))
}

fn parse_cherry_message(
    raw: &Value,
    blocks: &BlockIndex<'_>,
    report: &mut ImportReport,
) -> StoreResult<Option<ParsedMessage>> {
    let Some(mobj) = raw.as_object() else {
        report.push_warning("skipped malformed Cherry Studio message");
        return Ok(None);
    };
    let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Cherry Studio message with unknown role {role_raw:?}"
        ));
        return Ok(None);
    };

    let msg_id = extract_str(mobj, &["id", "uuid"]);
    let (text_parts, mut media) = split_media_parts(mobj.get("content"));
    let (mut content, mut reasoning) = extract_content_and_reasoning(text_parts.as_deref());

    if let Some(explicit_reasoning) = extract_str(
        mobj,
        &["reasoning_content", "reasoningContent", "reasoning"],
    ) && reasoning.is_none()
    {
        reasoning = Some(explicit_reasoning);
    }

    // Resolve Cherry Studio v1.2+ message blocks, embedded or linked by ID.
    let mut linked_blocks: Vec<Cow<'_, Value>> = Vec::new();
    if let Some(block_refs) = mobj.get("blocks").and_then(Value::as_array) {
        // Every linked block is copied, so a prepared file could fill the memory by naming
        // one large block many times.
        let mut linked_ids = HashSet::new();
        for br in block_refs {
            match br {
                Value::String(id) => {
                    if let Some(raw) = blocks.by_id.get(id)
                        && linked_ids.insert(id.as_str())
                    {
                        linked_blocks.push(Cow::Owned(parse_part(raw, report.format)?));
                    }
                }
                Value::Object(_) => linked_blocks.push(Cow::Borrowed(br)),
                _ => {}
            }
        }
    }
    if linked_blocks.is_empty()
        && let Some(id) = msg_id.as_deref()
        && let Some(rows) = blocks.by_message.get(id)
    {
        for raw in rows {
            linked_blocks.push(Cow::Owned(parse_part(raw, report.format)?));
        }
    }
    let (media_blocks, text_blocks): (Vec<&Value>, Vec<&Value>) = linked_blocks
        .iter()
        .map(Cow::as_ref)
        .partition(|b| is_media_part(b));
    media.extend(media_blocks);
    media.extend(listed_media(mobj, &["files", "images"]));

    // Text blocks only fill in for messages without inline content.
    if content.trim().is_empty() && !text_blocks.is_empty() {
        let arr = Value::Array(text_blocks.into_iter().cloned().collect());
        let (b_text, b_reasoning) = extract_content_and_reasoning(Some(&arr));
        if !b_text.trim().is_empty() {
            content = b_text;
        }
        if reasoning.is_none() {
            reasoning = b_reasoning;
        }
    }
    let (content, reasoning) = separate_inline_reasoning(role, content, reasoning);
    let attachments = media_attachments(
        "cherrystudio",
        msg_id.as_deref().unwrap_or(&content),
        &media,
    );

    let model_id = if role == Role::Assistant {
        extract_model_name(mobj.get("model"))
            .or_else(|| extract_str(mobj, &["modelId", "model_id"]))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        mobj.get("createdAt")
            .or_else(|| mobj.get("created_at"))
            .or_else(|| mobj.get("timestamp")),
    );

    Ok(Some(ParsedMessage {
        source_id: msg_id,
        role,
        content: placeholder_if_empty(content, &attachments),
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments,
    }))
}

fn extract_cherry_localstorage_topic_names(
    root: &RawFields<'_>,
    format: ImportSourceFormat,
) -> StoreResult<HashMap<String, String>> {
    let storage = match root.get("localStorage") {
        Some(storage) => object_fields(storage, format)?,
        None => None,
    };
    let snapshot = match storage.and_then(|fields| fields.get("persist:cherry-studio")) {
        Some(snapshot) => parse_part(snapshot, format)?,
        None => Value::Null,
    };
    Ok(snapshot
        .as_str()
        .map(topic_names_from_snapshot)
        .unwrap_or_default())
}

fn topic_names_from_snapshot(snapshot: &str) -> HashMap<String, String> {
    let mut names = HashMap::new();
    // The check of the whole file does not look into strings.
    let parse = |text: &str| {
        let limits = JsonLimits::other_apps(MAX_IMPORT_JSON_DEPTH);
        check_json_limits(text.as_bytes(), &limits).ok()?;
        serde_json::from_str::<Value>(text).ok()
    };
    let Some(Value::Object(persist)) = parse(snapshot) else {
        return names;
    };
    let Some(assistants_raw) = persist.get("assistants").and_then(Value::as_str) else {
        return names;
    };
    let Some(Value::Object(assistants_obj)) = parse(assistants_raw) else {
        return names;
    };
    if let Some(assistants) = assistants_obj.get("assistants").and_then(Value::as_array) {
        for assistant in assistants {
            if let Some(topics) = assistant.get("topics").and_then(Value::as_array) {
                for topic in topics {
                    if let Some(to) = topic.as_object()
                        && let (Some(id), Some(name)) = (
                            extract_str(to, &["id"]),
                            extract_str(to, &["name", "title"]),
                        )
                    {
                        names.insert(id, name);
                    }
                }
            }
        }
    }
    names
}
