//! Parser for Cherry Studio `indexedDB` backups and flat `topics`/`conversations` exports.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::attachments::{
    is_media_part, listed_media, media_attachments, placeholder_if_empty, split_media_parts,
};
use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, extract_content_and_reasoning,
    extract_model_name, extract_str, infer_provider, parse_role, parse_timestamp,
};
use super::reasoning::separate_inline_reasoning;
use super::types::ImportReport;

pub(super) fn parse_cherry_studio(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    let Some(root_obj) = root.as_object() else {
        return Err(StoreError::Import(
            "Cherry Studio export must be a JSON object".to_owned(),
        ));
    };

    // Optional topic titles recovered from localStorage redux snapshot (best-effort).
    let ls_topic_names = extract_cherry_localstorage_topic_names(root_obj);

    if let Some(idb) = root_obj
        .get("indexedDB")
        .or_else(|| root_obj.get("indexeddb"))
        .and_then(Value::as_object)
    {
        return parse_cherry_indexeddb(idb, &ls_topic_names, report);
    }

    let list = root_obj
        .get("topics")
        .or_else(|| root_obj.get("conversations"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            StoreError::Import(
                "Cherry Studio export missing `indexedDB`, `topics`, or `conversations`".to_owned(),
            )
        })?;

    let empty_blocks: HashMap<String, &Value> = HashMap::new();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        if let Some(conv) =
            parse_cherry_topic_entry(item, None, &empty_blocks, &ls_topic_names, report)
        {
            out.push(conv);
        } else {
            report.skipped += 1;
        }
    }
    Ok(out)
}

fn parse_cherry_indexeddb(
    idb: &serde_json::Map<String, Value>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    // Index optional message_blocks by block id and by messageId.
    let mut blocks_by_id: HashMap<String, &Value> = HashMap::new();
    let mut blocks_by_msg: HashMap<String, Vec<&Value>> = HashMap::new();
    if let Some(raw_blocks) = idb.get("message_blocks") {
        match raw_blocks {
            Value::Array(arr) => {
                for b in arr {
                    if let Some(bo) = b.as_object() {
                        if let Some(id) = extract_str(bo, &["id"]) {
                            blocks_by_id.insert(id, b);
                        }
                        if let Some(mid) = extract_str(bo, &["messageId", "message_id"]) {
                            blocks_by_msg.entry(mid).or_default().push(b);
                        }
                    }
                }
            }
            Value::Object(map) => {
                for (k, b) in map {
                    blocks_by_id.insert(k.clone(), b);
                    if let Some(mid) = b
                        .as_object()
                        .and_then(|bo| extract_str(bo, &["messageId", "message_id"]))
                    {
                        blocks_by_msg.entry(mid).or_default().push(b);
                    }
                }
            }
            _ => {}
        }
    }

    // Group separate `indexedDB.messages` records by topicId if present.
    let mut messages_by_topic: HashMap<String, Vec<&Value>> = HashMap::new();
    let mut topic_order_from_messages: Vec<String> = Vec::new();
    if let Some(raw_msgs) = idb.get("messages") {
        match raw_msgs {
            Value::Array(arr) => {
                for m in arr {
                    if let Some(mo) = m.as_object() {
                        let tid = extract_str(mo, &["topicId", "topic_id", "conversationId"])
                            .unwrap_or_else(|| "default-topic".to_owned());
                        if !messages_by_topic.contains_key(&tid) {
                            topic_order_from_messages.push(tid.clone());
                        }
                        messages_by_topic.entry(tid).or_default().push(m);
                    }
                }
            }
            Value::Object(map) => {
                for (tid, val) in map {
                    if let Some(arr) = val.as_array() {
                        if !messages_by_topic.contains_key(tid) {
                            topic_order_from_messages.push(tid.clone());
                        }
                        let entry = messages_by_topic.entry(tid.clone()).or_default();
                        for m in arr {
                            entry.push(m);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut handled_topics: HashSet<String> = HashSet::new();

    if let Some(raw_topics) = idb.get("topics") {
        let topic_items: Vec<&Value> = match raw_topics {
            Value::Array(arr) => arr.iter().collect(),
            Value::Object(map) => map.values().collect(),
            _ => Vec::new(),
        };
        for item in topic_items {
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
            if let Some(conv) = parse_cherry_topic_entry_with_block_index(
                item,
                extra_msgs,
                &blocks_by_id,
                &blocks_by_msg,
                ls_topic_names,
                report,
            ) {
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
            let parsed_msgs = parse_cherry_messages(msgs, &blocks_by_id, &blocks_by_msg, report);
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
    extra_msgs: Option<&[&Value]>,
    blocks_by_id: &HashMap<String, &Value>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let empty_msg_blocks: HashMap<String, Vec<&Value>> = HashMap::new();
    parse_cherry_topic_entry_with_block_index(
        item,
        extra_msgs,
        blocks_by_id,
        &empty_msg_blocks,
        ls_topic_names,
        report,
    )
}

fn parse_cherry_topic_entry_with_block_index(
    item: &Value,
    extra_msgs: Option<&[&Value]>,
    blocks_by_id: &HashMap<String, &Value>,
    blocks_by_msg: &HashMap<String, Vec<&Value>>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let Some(obj) = item.as_object() else {
        report.push_warning("skipped malformed Cherry Studio topic entry");
        return None;
    };
    let source_id = extract_str(obj, &["id", "topicId", "uuid"]);
    let title = extract_str(obj, &["name", "title"]).or_else(|| {
        source_id
            .as_deref()
            .and_then(|id| ls_topic_names.get(id).cloned())
    });
    let created_at = parse_timestamp(obj.get("createdAt").or_else(|| obj.get("created_at")));
    let updated_at = parse_timestamp(obj.get("updatedAt").or_else(|| obj.get("updated_at")));

    let embedded: Vec<&Value> = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();

    let combined: Vec<&Value> = if !embedded.is_empty() {
        embedded
    } else if let Some(ext) = extra_msgs {
        ext.to_vec()
    } else {
        Vec::new()
    };

    let parsed_msgs = parse_cherry_messages(&combined, blocks_by_id, blocks_by_msg, report);
    Some(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
        warnings: Vec::new(),
    })
}

fn parse_cherry_messages(
    raw_msgs: &[&Value],
    blocks_by_id: &HashMap<String, &Value>,
    blocks_by_msg: &HashMap<String, Vec<&Value>>,
    report: &mut ImportReport,
) -> Vec<ParsedMessage> {
    let mut out = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(mobj) = rm.as_object() else {
            report.push_warning("skipped malformed Cherry Studio message");
            continue;
        };
        let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            report.push_warning(format!(
                "skipped Cherry Studio message with unknown role {role_raw:?}"
            ));
            continue;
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
        let mut block_values: Vec<&Value> = Vec::new();
        if let Some(block_refs) = mobj.get("blocks").and_then(Value::as_array) {
            for br in block_refs {
                match br {
                    Value::String(bid) => {
                        if let Some(&bv) = blocks_by_id.get(bid) {
                            block_values.push(bv);
                        }
                    }
                    Value::Object(_) => block_values.push(br),
                    _ => {}
                }
            }
        }
        if block_values.is_empty()
            && let Some(mid) = msg_id.as_deref()
            && let Some(bvs) = blocks_by_msg.get(mid)
        {
            block_values.extend(bvs.iter().copied());
        }
        let (media_blocks, text_blocks): (Vec<&Value>, Vec<&Value>) =
            block_values.into_iter().partition(|b| is_media_part(b));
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

        out.push(ParsedMessage {
            source_id: msg_id,
            role,
            content: placeholder_if_empty(content, &attachments),
            reasoning,
            model_id,
            provider_id,
            created_at,
            attachments,
        });
    }
    out
}

fn extract_cherry_localstorage_topic_names(
    root: &serde_json::Map<String, Value>,
) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(ls) = root.get("localStorage").and_then(Value::as_object) else {
        return names;
    };
    let Some(persist_raw) = ls.get("persist:cherry-studio").and_then(Value::as_str) else {
        return names;
    };
    let Ok(Value::Object(persist)) = serde_json::from_str::<Value>(persist_raw) else {
        return names;
    };
    let Some(assistants_raw) = persist.get("assistants").and_then(Value::as_str) else {
        return names;
    };
    let Ok(Value::Object(assistants_obj)) = serde_json::from_str::<Value>(assistants_raw) else {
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
