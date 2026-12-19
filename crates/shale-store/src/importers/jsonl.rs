//! Streaming parser for JSONL transcripts (per-line turns and fine-tuning `{ "messages": [...] }`).

use std::collections::HashMap;
use std::io::BufRead;

use serde::Deserialize;
use shale_core::Role;

use crate::error::{StoreError, StoreResult};

use super::common::{
    ParsedBody, ParsedConversation, ParsedMessage, first_trimmed_non_empty, infer_provider,
    parse_role,
};
use super::persist::TxPersister;
use super::serde_helpers::{
    OptionObject, RawContent, RawModelName, RawTimestamp, de_lenient_opt_string, de_lenient_opt_vec,
};
use super::types::ImportReport;

#[derive(Deserialize, Default)]
struct RawJsonlMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default)]
    text: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

#[derive(Deserialize, Default)]
struct RawJsonlLine {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawJsonlMessage>>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    chat_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    conversation_title: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default)]
    text: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

fn convert_jsonl_message(
    msg: RawJsonlMessage,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = msg.role.as_deref().or(msg.sender.as_deref()).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped JSONL message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) = msg.content.or(msg.text).map_or_else(
        || (String::new(), None),
        RawContent::into_content_and_reasoning,
    );
    if reasoning.is_none() {
        reasoning = first_trimmed_non_empty([
            msg.reasoning.as_deref(),
            msg.reasoning_content.as_deref(),
            msg.thinking.as_deref(),
        ]);
    }
    if content.trim().is_empty() {
        report.push_warning("skipped JSONL message with empty content");
        return None;
    }

    let model_id = if role == Role::Assistant {
        msg.model.0.or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = msg
        .created_at
        .0
        .or(msg.created_at_camel.0)
        .or(msg.timestamp.0);

    Some(ParsedMessage {
        source_id: first_trimmed_non_empty([msg.id.as_deref(), msg.uuid.as_deref()]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}

pub(super) fn stream_jsonl<R: BufRead>(
    mut reader: R,
    default_title: Option<&str>,
    persister: &mut TxPersister<'_, '_>,
) -> StoreResult<()> {
    let mut grouped_order: Vec<String> = Vec::new();
    let mut grouped_msgs: HashMap<String, (Option<String>, Vec<ParsedMessage>)> = HashMap::new();
    let mut ungrouped_msgs: Vec<ParsedMessage> = Vec::new();
    let mut buffered_turn_messages: usize = 0;
    let mut valid_lines: usize = 0;
    let mut parse_errors: usize = 0;

    let mut line_buf = String::new();
    let mut line_idx: usize = 0;
    loop {
        line_buf.clear();
        let read = reader.read_line(&mut line_buf)?;
        if read == 0 {
            break;
        }
        let current_line_no = line_idx + 1;
        line_idx += 1;
        let line = line_buf.trim();
        if line.is_empty() {
            continue;
        }

        let parsed_line: OptionObject<RawJsonlLine> = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                parse_errors += 1;
                persister.record_skipped(Some(format!(
                    "skipped malformed JSONL line {current_line_no}: {err}"
                )));
                continue;
            }
        };
        let Some(obj) = parsed_line.0 else {
            parse_errors += 1;
            persister.record_skipped(Some(format!(
                "skipped non-object JSONL line {current_line_no}"
            )));
            continue;
        };

        // Shape A: OpenAI fine-tuning record `{ "messages": [ { "role": ..., "content": ... } ] }`
        if let Some(arr) = obj.messages {
            let record_model = obj.model.0;
            let record_time = obj
                .created_at
                .0
                .or(obj.created_at_camel.0)
                .or(obj.timestamp.0);
            let mut msgs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(mo) = item.0
                    && let Some(pm) =
                        convert_jsonl_message(mo, record_model.as_deref(), persister.report_mut())
                {
                    msgs.push(pm);
                }
            }
            valid_lines += 1;
            let source_id = first_trimmed_non_empty([
                obj.id.as_deref(),
                obj.conversation_id.as_deref(),
                obj.uuid.as_deref(),
            ])
            .or_else(|| Some(format!("jsonl-line-{current_line_no}")));
            let title = first_trimmed_non_empty([obj.title.as_deref(), obj.name.as_deref()]);
            persister.push_parsed(ParsedConversation {
                source_id,
                title,
                created_at: record_time,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            })?;
            continue;
        }

        // Shape B: Per-line message `{ "role": ..., "content": ..., "model"?, "created_at"? }`
        let cid = first_trimmed_non_empty([
            obj.conversation_id.as_deref(),
            obj.session_id.as_deref(),
            obj.chat_id.as_deref(),
        ]);
        let conv_title =
            first_trimmed_non_empty([obj.title.as_deref(), obj.conversation_title.as_deref()]);
        let msg = RawJsonlMessage {
            id: obj.id,
            uuid: obj.uuid,
            role: obj.role,
            sender: obj.sender,
            content: obj.content,
            text: obj.text,
            reasoning: obj.reasoning,
            reasoning_content: obj.reasoning_content,
            thinking: obj.thinking,
            model: obj.model,
            created_at: obj.created_at,
            created_at_camel: obj.created_at_camel,
            timestamp: obj.timestamp,
        };
        if let Some(pm) = convert_jsonl_message(msg, None, persister.report_mut()) {
            valid_lines += 1;
            buffered_turn_messages = buffered_turn_messages.saturating_add(1);
            persister.check_additional_messages(buffered_turn_messages)?;
            if let Some(cid) = cid {
                if !grouped_msgs.contains_key(&cid) {
                    grouped_order.push(cid.clone());
                }
                let entry = grouped_msgs
                    .entry(cid)
                    .or_insert_with(|| (None, Vec::new()));
                if entry.0.is_none() && conv_title.is_some() {
                    entry.0 = conv_title;
                }
                entry.1.push(pm);
            } else {
                ungrouped_msgs.push(pm);
            }
        } else {
            persister.record_skipped(None);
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
            persister.push_parsed(ParsedConversation {
                source_id: Some(cid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            })?;
        }
    }

    if !ungrouped_msgs.is_empty() {
        persister.push_parsed(ParsedConversation {
            source_id: None,
            title: default_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            created_at: None,
            updated_at: None,
            body: ParsedBody::Linear(ungrouped_msgs),
        })?;
    }

    Ok(())
}
