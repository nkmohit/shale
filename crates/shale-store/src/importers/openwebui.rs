//! Parser for Open WebUI exports with full branch tree preservation.

use serde_json::Value;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::attachments::{
    listed_media, media_attachments, placeholder_if_empty, split_media_parts,
};
use super::common::{
    ParsedBody, ParsedConversation, ParsedGraphNode, ParsedMessage, extract_content_and_reasoning,
    extract_model_name, extract_str, infer_provider, parse_role, parse_timestamp,
};
use super::raw_json::{list_items, parse_part, parse_root};
use super::reasoning::separate_inline_reasoning;
use super::types::ImportReport;

pub(super) fn parse_open_webui(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let format = report.format;
    let root = parse_root(text, format)?;
    let entries = match list_items(root, format)? {
        Some(entries) => entries,
        None if root.get().starts_with('{') => vec![root],
        None => {
            return Err(StoreError::Import(
                "Open WebUI export must be a JSON array or object".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry = parse_part(entry, format)?;
        let Some(eobj) = entry.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped non-object entry in Open WebUI export");
            continue;
        };

        let chat_obj = eobj.get("chat").and_then(Value::as_object).unwrap_or(eobj);

        let source_id = extract_str(eobj, &["id"]).or_else(|| extract_str(chat_obj, &["id"]));
        let title = extract_str(eobj, &["title"]).or_else(|| extract_str(chat_obj, &["title"]));
        let created_at = parse_timestamp(
            eobj.get("created_at")
                .or_else(|| chat_obj.get("timestamp"))
                .or_else(|| chat_obj.get("created_at")),
        );
        let updated_at = parse_timestamp(
            eobj.get("updated_at")
                .or_else(|| chat_obj.get("updated_at")),
        );
        let default_model = chat_obj
            .get("models")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|v| extract_model_name(Some(v)));

        // Prefer `chat.history.messages` map so branching trees are preserved.
        if let Some(history) = chat_obj.get("history").and_then(Value::as_object)
            && let Some(msg_map) = history.get("messages").and_then(Value::as_object)
            && !msg_map.is_empty()
        {
            let warnings = unread_reasoning_warning(msg_map.values());
            let active_leaf = extract_str(history, &["currentId", "current_id"]);
            let mut nodes = Vec::with_capacity(msg_map.len());
            for (map_key, mval) in msg_map {
                let Some(mobj) = mval.as_object() else {
                    report.push_warning("skipped malformed Open WebUI history node");
                    continue;
                };
                let node_id = extract_str(mobj, &["id"]).unwrap_or_else(|| map_key.clone());
                let parent_id = extract_str(mobj, &["parentId", "parent_id"]);
                let children_order: Vec<String> = mobj
                    .get("childrenIds")
                    .or_else(|| mobj.get("children_ids"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                let parsed_msg = parse_open_webui_message(mobj, default_model.as_deref(), report);
                nodes.push(ParsedGraphNode {
                    source_id: node_id,
                    parent_source_id: parent_id,
                    children_order,
                    message: parsed_msg,
                });
            }

            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Graph {
                    nodes,
                    active_leaf_source_id: active_leaf,
                },
                warnings,
            });
            continue;
        }

        // Fall back to flat `chat.messages` array.
        if let Some(raw_msgs) = chat_obj.get("messages").and_then(Value::as_array) {
            let mut linear = Vec::with_capacity(raw_msgs.len());
            for rm in raw_msgs {
                let Some(mobj) = rm.as_object() else {
                    report.push_warning("skipped malformed Open WebUI message");
                    continue;
                };
                if let Some(pm) = parse_open_webui_message(mobj, default_model.as_deref(), report) {
                    linear.push(pm);
                }
            }
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Linear(linear),
                warnings: unread_reasoning_warning(raw_msgs),
            });
        } else {
            report.skipped += 1;
            report.push_warning("skipped Open WebUI entry with neither history nor messages");
        }
    }

    Ok(out)
}

/// Newer releases keep the steps of an answer, reasoning included, in an `output` list
/// next to the text. Shale reads only the text, so it says how much it left out.
fn unread_reasoning_warning<'a>(messages: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    let count = messages
        .into_iter()
        .filter_map(|message| message.get("output").and_then(Value::as_array))
        .filter(|output| {
            output
                .iter()
                .any(|step| step.get("type").and_then(Value::as_str) == Some("reasoning"))
        })
        .count();
    if count == 0 {
        return Vec::new();
    }
    vec![format!(
        "{count} answer(s) imported without the reasoning that the export keeps separately"
    )]
}

fn parse_open_webui_message(
    mobj: &serde_json::Map<String, Value>,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Open WebUI message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (text_parts, mut media) = split_media_parts(mobj.get("content"));
    let (content, mut reasoning) = extract_content_and_reasoning(text_parts.as_deref());
    if reasoning.is_none() {
        reasoning = extract_str(mobj, &["reasoning", "reasoning_content", "thinking"]);
    }
    let (content, reasoning) = separate_inline_reasoning(role, content, reasoning);

    let source_id = extract_str(mobj, &["id"]);
    media.extend(listed_media(mobj, &["files"]));
    let attachments = media_attachments(
        "openwebui",
        source_id.as_deref().unwrap_or(&content),
        &media,
    );

    let model_id = if role == Role::Assistant {
        extract_model_name(mobj.get("model"))
            .or_else(|| extract_str(mobj, &["modelName", "model_name"]))
            .or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        mobj.get("timestamp")
            .or_else(|| mobj.get("created_at"))
            .or_else(|| mobj.get("createdAt")),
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
