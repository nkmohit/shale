//! Parser for Anthropic Claude `conversations.json` exports.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use shale_core::{Attachment, AttachmentId, AttachmentKind, ProviderKind, Role};

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, derive_uuid,
    extract_content_and_reasoning, extract_model_name, extract_str, infer_provider, parse_role,
    parse_timestamp,
};
use super::types::ImportReport;

pub(super) fn parse_claude(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;

    let items: Vec<&Value> = match &root {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(obj) => {
            if let Some(arr) = obj.get("conversations").and_then(Value::as_array) {
                arr.iter().collect()
            } else {
                vec![&root]
            }
        }
        _ => {
            return Err(StoreError::Import(
                "Claude export must be a JSON array or conversation object".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped non-object entry in Claude export");
            continue;
        };

        let source_id = extract_str(obj, &["uuid", "id"]);
        let title = extract_str(obj, &["name", "title"]);
        let created_at = parse_timestamp(obj.get("created_at"));
        let updated_at = parse_timestamp(obj.get("updated_at"));
        let conv_model = extract_model_name(obj.get("model"));

        let Some(raw_msgs) = obj.get("chat_messages").and_then(Value::as_array) else {
            report.skipped += 1;
            report.push_warning("skipped Claude conversation missing chat_messages array");
            continue;
        };

        // Detect whether this Claude conversation carries valid parent_message_uuid links.
        let mut msg_ids: HashSet<String> = HashSet::new();
        for rm in raw_msgs {
            if let Some(id) = rm.as_object().and_then(|m| extract_str(m, &["uuid", "id"])) {
                msg_ids.insert(id);
            }
        }
        let has_tree_links = raw_msgs.iter().any(|rm| {
            rm.as_object()
                .and_then(|m| extract_str(m, &["parent_message_uuid", "parent_id"]))
                .is_some_and(|p| msg_ids.contains(&p))
        });

        let mut parsed_linear: Vec<ParsedMessage> = Vec::new();
        let mut parsed_nodes: Vec<ParsedGraphNode> = Vec::new();
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();

        for (idx, rm) in raw_msgs.iter().enumerate() {
            let Some(mobj) = rm.as_object() else {
                report.push_warning("skipped malformed message in Claude conversation");
                continue;
            };
            let role_raw = mobj
                .get("sender")
                .or_else(|| mobj.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(role) = parse_role(role_raw) else {
                report.push_warning(format!(
                    "skipped Claude message with unknown sender {role_raw:?}"
                ));
                continue;
            };

            let (content_from_blocks, reasoning) =
                extract_content_and_reasoning(mobj.get("content"));
            let fallback_text = mobj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let content = if !content_from_blocks.trim().is_empty() {
                content_from_blocks
            } else {
                fallback_text
            };

            let msg_source_id = extract_str(mobj, &["uuid", "id"]);
            let model_id = if role == Role::Assistant {
                extract_model_name(mobj.get("model")).or_else(|| conv_model.clone())
            } else {
                None
            };
            let provider_id =
                infer_provider(role, model_id.as_deref(), Some(ProviderKind::Anthropic));
            let msg_time =
                parse_timestamp(mobj.get("created_at").or_else(|| mobj.get("updated_at")));
            let attachments = parse_claude_attachments(mobj, msg_source_id.as_deref(), idx);

            let pm = ParsedMessage {
                source_id: msg_source_id.clone(),
                role,
                content,
                reasoning,
                model_id,
                provider_id,
                created_at: msg_time,
                attachments,
            };

            if has_tree_links {
                let node_id = msg_source_id.unwrap_or_else(|| format!("claude-node-{idx}"));
                let parent_id = extract_str(mobj, &["parent_message_uuid", "parent_id"])
                    .filter(|p| msg_ids.contains(p));
                if let Some(ref pid) = parent_id {
                    children_map
                        .entry(pid.clone())
                        .or_default()
                        .push(node_id.clone());
                }
                parsed_nodes.push(ParsedGraphNode {
                    source_id: node_id,
                    parent_source_id: parent_id,
                    children_order: Vec::new(),
                    message: Some(pm),
                });
            } else {
                parsed_linear.push(pm);
            }
        }

        if has_tree_links {
            for node in &mut parsed_nodes {
                if let Some(kids) = children_map.remove(&node.source_id) {
                    node.children_order = kids;
                }
            }
            let active_leaf = extract_str(obj, &["current_leaf_message_uuid"]);
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Graph {
                    nodes: parsed_nodes,
                    active_leaf_source_id: active_leaf,
                },
            });
        } else {
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Linear(parsed_linear),
            });
        }
    }

    Ok(out)
}

fn parse_claude_attachments(
    mobj: &serde_json::Map<String, Value>,
    msg_id: Option<&str>,
    msg_idx: usize,
) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let salt = msg_id.unwrap_or("msg");

    if let Some(arr) = mobj.get("attachments").and_then(Value::as_array) {
        for (i, a) in arr.iter().enumerate() {
            if let Some(ao) = a.as_object() {
                let name = extract_str(ao, &["file_name", "name"])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type = extract_str(ao, &["file_type", "mime_type"])
                    .unwrap_or_else(|| "application/octet-stream".to_owned());
                let size_bytes = ao
                    .get("file_size")
                    .or_else(|| ao.get("size"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-attachment",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes,
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    if let Some(files) = mobj.get("files").and_then(Value::as_array) {
        for (i, f) in files.iter().enumerate() {
            if let Some(fo) = f.as_object()
                && let Some(name) = extract_str(fo, &["file_name", "name"])
            {
                let mime_type = extract_str(fo, &["file_type", "mime_type"])
                    .unwrap_or_else(|| guess_mime_from_name(&name).to_owned());
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-file",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes: fo.get("file_size").and_then(Value::as_u64).unwrap_or(0),
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    attachments
}

fn guess_mime_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}
