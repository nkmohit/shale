//! Parser for Shale native JSON exports (`export_conversation_json` round-trip).

use serde_json::Value;

use crate::error::{StoreError, StoreResult};
use crate::export::parse_conversation_json;

use super::common::{ParsedBody, ParsedConversation};
use super::types::ImportReport;

pub(super) fn parse_shale_json(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|e| StoreError::Import(format!("invalid Shale JSON array: {e}")))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let item_str = serde_json::to_string(&item)?;
            match parse_conversation_json(&item_str) {
                Ok(tree) => out.push(ParsedConversation {
                    source_id: Some(tree.conversation().id.to_string()),
                    title: Some(tree.conversation().title.clone()),
                    created_at: Some(tree.conversation().created_at),
                    updated_at: Some(tree.conversation().updated_at),
                    body: ParsedBody::NativeTree(tree),
                    warnings: Vec::new(),
                }),
                Err(err) => {
                    report.skipped += 1;
                    report.push_warning(format!("skipped invalid Shale JSON entry: {err}"));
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
            body: ParsedBody::NativeTree(tree),
            warnings: Vec::new(),
        }])
    }
}
