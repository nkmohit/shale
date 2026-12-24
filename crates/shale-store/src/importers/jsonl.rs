//! Parser for JSONL exports (turn-per-line and OpenAI fine-tuning `{ messages: [...] }`).

use std::collections::HashMap;

use serde_json::Value;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, extract_content_and_reasoning,
    extract_model_name, extract_str, infer_provider, parse_role, parse_timestamp,
};
use super::reasoning::separate_inline_reasoning;
use super::types::ImportReport;

pub(super) fn parse_jsonl(
    text: &str,
    default_title: Option<&str>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let mut conversations: Vec<ParsedConversation> = Vec::new();
    let mut grouped_order: Vec<String> = Vec::new();
    let mut grouped_msgs: HashMap<String, (Option<String>, Vec<ParsedMessage>)> = HashMap::new();
    let mut ungrouped_msgs: Vec<ParsedMessage> = Vec::new();
    let mut valid_lines: usize = 0;
    let mut parse_errors: usize = 0;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let val: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                parse_errors += 1;
                report.skipped += 1;
                report.push_warning(format!(
                    "skipped malformed JSONL line {}: {err}",
                    line_idx + 1
                ));
                continue;
            }
        };
        let Some(obj) = val.as_object() else {
            parse_errors += 1;
            report.skipped += 1;
            report.push_warning(format!("skipped non-object JSONL line {}", line_idx + 1));
            continue;
        };

        // Shape A: OpenAI fine-tuning record `{ "messages": [ { "role": ..., "content": ... } ] }`
        if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
            let record_model = extract_model_name(obj.get("model"));
            let record_time = parse_timestamp(
                obj.get("created_at")
                    .or_else(|| obj.get("createdAt"))
                    .or_else(|| obj.get("timestamp")),
            );
            let mut msgs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(mo) = item.as_object()
                    && let Some(pm) = parse_jsonl_message(mo, record_model.as_deref(), report)
                {
                    msgs.push(pm);
                }
            }
            valid_lines += 1;
            let source_id = extract_str(obj, &["id", "conversation_id", "uuid"])
                .or_else(|| Some(format!("jsonl-line-{}", line_idx + 1)));
            let title = extract_str(obj, &["title", "name"]);
            conversations.push(ParsedConversation {
                source_id,
                title,
                created_at: record_time,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
                warnings: Vec::new(),
            });
            continue;
        }

        // Shape B: Per-line message `{ "role": ..., "content": ..., "model"?, "created_at"? }`
        if let Some(pm) = parse_jsonl_message(obj, None, report) {
            valid_lines += 1;
            if let Some(cid) = extract_str(obj, &["conversation_id", "session_id", "chat_id"]) {
                let title = extract_str(obj, &["title", "conversation_title"]);
                if !grouped_msgs.contains_key(&cid) {
                    grouped_order.push(cid.clone());
                }
                let entry = grouped_msgs
                    .entry(cid)
                    .or_insert_with(|| (None, Vec::new()));
                if entry.0.is_none() && title.is_some() {
                    entry.0 = title;
                }
                entry.1.push(pm);
            } else {
                ungrouped_msgs.push(pm);
            }
        } else {
            report.skipped += 1;
        }
    }

    if valid_lines == 0 {
        return Err(StoreError::Import(format!(
            "JSONL input contained no valid conversation records ({parse_errors} malformed line{})",
            if parse_errors == 1 { "" } else { "s" }
        )));
    }

    for cid in grouped_order {
        if let Some((title, msgs)) = grouped_msgs.remove(&cid) {
            conversations.push(ParsedConversation {
                source_id: Some(cid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
                warnings: Vec::new(),
            });
        }
    }

    if !ungrouped_msgs.is_empty() {
        conversations.push(ParsedConversation {
            source_id: None,
            title: default_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            created_at: None,
            updated_at: None,
            body: ParsedBody::Linear(ungrouped_msgs),
            warnings: Vec::new(),
        });
    }

    Ok(conversations)
}

fn parse_jsonl_message(
    obj: &serde_json::Map<String, Value>,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = obj
        .get("role")
        .or_else(|| obj.get("sender"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped JSONL message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) =
        extract_content_and_reasoning(obj.get("content").or_else(|| obj.get("text")));
    if reasoning.is_none() {
        reasoning = extract_str(obj, &["reasoning", "reasoning_content", "thinking"]);
    }
    let (content, reasoning) = separate_inline_reasoning(role, content, reasoning);
    if content.trim().is_empty() {
        report.push_warning("skipped JSONL message with empty content");
        return None;
    }

    let model_id = if role == Role::Assistant {
        extract_model_name(obj.get("model")).or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        obj.get("created_at")
            .or_else(|| obj.get("createdAt"))
            .or_else(|| obj.get("timestamp")),
    );

    Some(ParsedMessage {
        source_id: extract_str(obj, &["id", "uuid"]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}
