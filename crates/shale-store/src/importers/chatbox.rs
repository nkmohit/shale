//! Parser for Chatbox `chat-sessions` JSON exports.

use serde_json::Value;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, extract_content_and_reasoning,
    extract_model_name, extract_str, infer_provider, parse_role, parse_timestamp,
};
use super::types::ImportReport;

pub(super) fn parse_chatbox(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;

    // Note: Intentionally ignore any `settings` section so API keys are never touched.
    let sessions: &[Value] = match &root {
        Value::Object(obj) => obj
            .get("chat-sessions")
            .or_else(|| obj.get("chatSessions"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                StoreError::Import("Chatbox export missing `chat-sessions` array".to_owned())
            })?,
        Value::Array(arr) => arr.as_slice(),
        _ => {
            return Err(StoreError::Import(
                "Chatbox export must be a JSON object or array".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(sessions.len());
    for session in sessions {
        let Some(sobj) = session.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped malformed Chatbox session entry");
            continue;
        };

        let source_id = extract_str(sobj, &["id", "uuid"]);
        let title = extract_str(sobj, &["name", "title"]);
        let created_at = parse_timestamp(sobj.get("createdAt").or_else(|| sobj.get("created_at")));
        let updated_at = parse_timestamp(sobj.get("updatedAt").or_else(|| sobj.get("updated_at")));

        let Some(raw_msgs) = sobj.get("messages").and_then(Value::as_array) else {
            report.skipped += 1;
            report.push_warning("skipped Chatbox session missing messages array");
            continue;
        };

        let mut parsed_msgs = Vec::with_capacity(raw_msgs.len());
        for rm in raw_msgs {
            let Some(mobj) = rm.as_object() else {
                report.push_warning("skipped malformed message in Chatbox session");
                continue;
            };
            let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
            let Some(role) = parse_role(role_raw) else {
                report.push_warning(format!(
                    "skipped Chatbox message with unknown role {role_raw:?}"
                ));
                continue;
            };

            let (mut content, mut reasoning) = extract_content_and_reasoning(
                mobj.get("contentParts").or_else(|| mobj.get("content")),
            );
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

            let model_id = if role == Role::Assistant {
                extract_model_name(mobj.get("model"))
            } else {
                None
            };
            let provider_id = infer_provider(role, model_id.as_deref(), None);
            let msg_time = parse_timestamp(
                mobj.get("timestamp")
                    .or_else(|| mobj.get("createdAt"))
                    .or_else(|| mobj.get("created_at")),
            );

            parsed_msgs.push(ParsedMessage {
                source_id: extract_str(mobj, &["id", "uuid"]),
                role,
                content,
                reasoning,
                model_id,
                provider_id,
                created_at: msg_time,
                attachments: Vec::new(),
            });
        }

        out.push(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(parsed_msgs),
            warnings: Vec::new(),
        });
    }

    Ok(out)
}
