//! Parser for Shale native JSON exports (`export_conversation_json` round-trip).

use serde_json::Value;
use serde_json::value::RawValue;

use crate::error::{StoreError, StoreResult};
use crate::export::parse_conversation_json;

use super::common::{ParsedBody, ParsedConversation};
use super::persist::quoted_title;
use super::types::ImportReport;

pub(super) fn parse_shale_json(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        let invalid = |e| StoreError::Import(format!("invalid Shale JSON array: {e}"));
        let arr: Vec<&RawValue> = serde_json::from_str(trimmed).map_err(invalid)?;
        let mut out = Vec::with_capacity(arr.len());
        for (index, item) in arr.into_iter().enumerate() {
            // Only one entry is held as a `Value` at a time. It settles repeated keys,
            // which would otherwise make the entry unreadable.
            let item: Value = serde_json::from_str(item.get()).map_err(|e| {
                StoreError::Import(format!(
                    "invalid Shale JSON array, counted from the start of entry {}: {e}",
                    index + 1
                ))
            })?;
            let item_str = serde_json::to_string(&item)?;
            match parse_conversation_json(&item_str) {
                Ok(tree) => out.push(ParsedConversation {
                    source_id: Some(tree.conversation().id.to_string()),
                    title: Some(tree.conversation().title.clone()),
                    created_at: Some(tree.conversation().created_at),
                    updated_at: Some(tree.conversation().updated_at),
                    body: ParsedBody::NativeTree(Box::new(tree)),
                    warnings: Vec::new(),
                }),
                Err(err) => {
                    report.skipped += 1;
                    let title = item
                        .pointer("/conversation/title")
                        .and_then(Value::as_str)
                        .map(|title| format!(" ({})", quoted_title(title)))
                        .unwrap_or_default();
                    report.push_warning(format!(
                        "skipped entry {} of the file{title}: {err}",
                        index + 1
                    ));
                }
            }
        }
        Ok(out)
    } else {
        let tree = parse_conversation_json(trimmed).map_err(|e| match e {
            StoreError::Json(je) => StoreError::Import(format!("invalid Shale JSON export: {je}")),
            other => other,
        })?;
        Ok(vec![ParsedConversation {
            source_id: Some(tree.conversation().id.to_string()),
            title: Some(tree.conversation().title.clone()),
            created_at: Some(tree.conversation().created_at),
            updated_at: Some(tree.conversation().updated_at),
            body: ParsedBody::NativeTree(Box::new(tree)),
            warnings: Vec::new(),
        }])
    }
}
