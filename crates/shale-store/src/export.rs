//! Conversation export to Markdown and JSON.
//!
//! Exports contain conversation content only: they never include API keys or
//! MCP secrets (those never enter the database), and Markdown omits attachment
//! payloads, listing attachment names only.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use shale_core::{Conversation, ConversationTree, Message, MessageStatus, Role};

use crate::error::{StoreError, StoreResult};
use crate::importers::MAX_SHALE_JSON_IMPORT_BYTES;

/// Format marker written into JSON exports.
pub const EXPORT_FORMAT: &str = "shale.conversation";
/// Current JSON export schema version.
pub const EXPORT_VERSION: u32 = 1;
/// Document-level HTML comment marker written into Shale Markdown exports so
/// [`crate::importers`] knows export trailers are explicitly delimited.
pub(crate) const MARKDOWN_EXPORT_MARKER: &str = "<!-- shale:markdown v=2 -->";
/// Opening HTML comment marker delimiting Shale-generated Markdown export trailers.
pub(crate) const MARKDOWN_META_START: &str = "<!-- shale:meta:start -->";
/// Closing HTML comment marker delimiting Shale-generated Markdown export trailers.
pub(crate) const MARKDOWN_META_END: &str = "<!-- shale:meta:end -->";

#[derive(Serialize)]
struct JsonExportRef<'a> {
    format: &'static str,
    version: u32,
    conversation: &'a Conversation,
    messages: Vec<&'a Message>,
}

#[derive(Deserialize)]
struct JsonExportOwned {
    format: String,
    version: u32,
    conversation: Conversation,
    messages: Vec<Message>,
}

fn sorted_messages(tree: &ConversationTree) -> Vec<&Message> {
    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    messages
}

/// Exports the full tree (every branch) as pretty-printed JSON.
///
/// The output round-trips through [`parse_conversation_json`]. A conversation too
/// large to import again is refused with [`StoreError::ExportTooLarge`], so an
/// export never turns out to be unusable when it is needed.
pub fn export_conversation_json(tree: &ConversationTree) -> StoreResult<String> {
    let export = JsonExportRef {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        conversation: tree.conversation(),
        messages: sorted_messages(tree),
    };
    let json = serde_json::to_string_pretty(&export)?;
    ensure_importable_size(json.len(), MAX_SHALE_JSON_IMPORT_BYTES)?;
    Ok(json)
}

fn ensure_importable_size(bytes: usize, limit: usize) -> StoreResult<()> {
    if bytes > limit {
        return Err(StoreError::ExportTooLarge { bytes, limit });
    }
    Ok(())
}

/// Rebuilds a [`ConversationTree`] from [`export_conversation_json`] output.
pub fn parse_conversation_json(json: &str) -> StoreResult<ConversationTree> {
    let parsed: JsonExportOwned = serde_json::from_str(json)?;
    if parsed.format != EXPORT_FORMAT {
        return Err(StoreError::Import(format!(
            "unrecognised export format {:?}",
            parsed.format
        )));
    }
    if parsed.version == 0 {
        return Err(StoreError::Import(
            "export version 0 is invalid; minimum supported version is 1".into(),
        ));
    }
    if parsed.version > EXPORT_VERSION {
        return Err(StoreError::Import(format!(
            "export version {} is newer than supported version {EXPORT_VERSION}",
            parsed.version
        )));
    }
    Ok(ConversationTree::from_messages(
        parsed.conversation,
        parsed.messages,
    )?)
}

fn role_heading(role: Role) -> &'static str {
    match role {
        Role::System => "System",
        Role::User => "User",
        Role::Assistant => "Assistant",
        Role::Tool => "Tool",
    }
}

fn sanitize_markdown_heading(raw: &str) -> String {
    raw.split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Exports the active branch as readable Markdown.
///
/// The header lists models used and timestamps. When the conversation has
/// alternative branches, a note says only the active branch is included and
/// each message that has siblings is labelled with its position (`branch 2 of 3`).
#[must_use]
pub fn export_conversation_markdown(tree: &ConversationTree) -> String {
    let conv = tree.conversation();
    let path = tree.current_active_path();

    let mut out = String::new();
    let title = sanitize_markdown_heading(&conv.title);
    let _ = writeln!(
        out,
        "# {}\n",
        if title.is_empty() { "Untitled" } else { &title }
    );
    let _ = writeln!(
        out,
        "- **Created:** {}",
        conv.created_at.format("%Y-%m-%d %H:%M UTC")
    );
    let _ = writeln!(
        out,
        "- **Updated:** {}",
        conv.updated_at.format("%Y-%m-%d %H:%M UTC")
    );

    let models: BTreeSet<String> = path
        .iter()
        .filter_map(|m| m.model_id.as_deref())
        .map(str::to_owned)
        .collect();
    if !models.is_empty() {
        let _ = writeln!(
            out,
            "- **Models:** {}",
            models.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    let _ = writeln!(
        out,
        "- **Messages:** {} on exported branch ({} total in conversation)",
        path.len(),
        tree.len()
    );

    let branch_points = path
        .iter()
        .filter(|m| tree.sibling_slice(m.id).1 > 1)
        .count();
    if branch_points > 0 {
        let _ = writeln!(
            out,
            "\n> **Branches:** this conversation has {branch_points} branch point{} on the exported path. \
             Only the active branch is included below; alternatives are omitted.",
            if branch_points == 1 { "" } else { "s" }
        );
    }
    let _ = writeln!(out, "\n---\n{MARKDOWN_EXPORT_MARKER}");

    for msg in path {
        out.push('\n');
        write_message(&mut out, tree, msg);
    }
    out
}

fn write_message(out: &mut String, tree: &ConversationTree, msg: &Message) {
    let mut heading = role_heading(msg.role).to_owned();
    if let Some(model) = &msg.model_id {
        let _ = write!(heading, " · {model}");
    }
    let (idx, total, _) = tree.sibling_slice(msg.id);
    if total > 1 {
        let _ = write!(heading, " — branch {} of {total}", idx + 1);
    }
    let _ = writeln!(out, "## {heading}\n");

    if let Some(reasoning) = msg.reasoning.as_deref().filter(|r| !r.trim().is_empty()) {
        out.push_str("<details>\n<summary>Reasoning</summary>\n\n");
        out.push_str(reasoning.trim_end());
        out.push_str("\n\n</details>\n\n");
    }

    out.push_str(msg.content.trim_end());
    out.push_str("\n\n");

    let mut trailers: Vec<String> = Vec::new();
    if !msg.attachments.is_empty() {
        let names: Vec<String> = msg
            .attachments
            .iter()
            .map(|a| sanitize_markdown_heading(&a.name))
            .collect();
        trailers.push(format!("_Attachments: {}_", names.join(", ")));
    }
    for call in &msg.tool_calls {
        trailers.push(format!(
            "_Tool call: `{}` on `{}`_",
            sanitize_markdown_heading(&call.tool_name),
            sanitize_markdown_heading(&call.server_id)
        ));
    }
    match &msg.status {
        MessageStatus::Cancelled => trailers.push("_(generation cancelled)_".to_owned()),
        MessageStatus::Error(e) => {
            trailers.push(format!(
                "_(generation failed: {})_",
                sanitize_markdown_heading(e)
            ));
        }
        MessageStatus::Pending | MessageStatus::Streaming => {
            trailers.push("_(generation in progress at export time)_".to_owned());
        }
        MessageStatus::Complete => {}
    }
    if let Some(usage) = msg.usage {
        trailers.push(format!(
            "_Tokens: {} in / {} out_",
            usage.input_tokens, usage.output_tokens
        ));
    }

    if !trailers.is_empty() {
        let _ = writeln!(out, "{MARKDOWN_META_START}");
        out.push_str(&trailers.join("\n\n"));
        let _ = writeln!(out, "\n{MARKDOWN_META_END}\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use shale_core::ProviderKind;

    #[test]
    fn parse_conversation_json_rejects_version_zero_and_future_version()
    -> Result<(), Box<dyn std::error::Error>> {
        let conv = Conversation::new("Version Test");
        let tree = ConversationTree::new(conv);
        let valid = export_conversation_json(&tree)?;

        let mut v0_doc: serde_json::Value = serde_json::from_str(&valid)?;
        v0_doc["version"] = serde_json::json!(0);
        let v0_str = serde_json::to_string(&v0_doc)?;
        assert!(matches!(
            parse_conversation_json(&v0_str),
            Err(StoreError::Import(_))
        ));

        let mut v_future_doc: serde_json::Value = serde_json::from_str(&valid)?;
        v_future_doc["version"] = serde_json::json!(EXPORT_VERSION + 1);
        let v_future_str = serde_json::to_string(&v_future_doc)?;
        assert!(matches!(
            parse_conversation_json(&v_future_str),
            Err(StoreError::Import(_))
        ));

        // Valid version 1 still succeeds.
        let parsed = parse_conversation_json(&valid)?;
        assert_eq!(parsed.conversation().title, "Version Test");
        Ok(())
    }

    #[test]
    fn export_size_guard_allows_the_import_limit_and_refuses_one_byte_more() {
        assert!(ensure_importable_size(64, 64).is_ok());
        assert!(matches!(
            ensure_importable_size(65, 64),
            Err(StoreError::ExportTooLarge {
                bytes: 65,
                limit: 64
            })
        ));
    }

    #[test]
    fn export_markdown_flattens_embedded_newlines_in_title()
    -> Result<(), Box<dyn std::error::Error>> {
        let conv = Conversation::new("Line One\r\nLine Two\n\n  Line Three  ");
        let tree = ConversationTree::new(conv);
        let md = export_conversation_markdown(&tree);
        let first_line = md.lines().next().unwrap_or("");
        assert_eq!(first_line, "# Line One Line Two Line Three");

        // Whitespace-and-newline-only title falls back to Untitled.
        let blank_conv = Conversation::new("  \n\r\n\t  ");
        let blank_tree = ConversationTree::new(blank_conv);
        let blank_md = export_conversation_markdown(&blank_tree);
        assert_eq!(blank_md.lines().next().unwrap_or(""), "# Untitled");
        Ok(())
    }

    #[test]
    fn export_markdown_reports_branch_positions_with_out_of_order_inserts()
    -> Result<(), Box<dyn std::error::Error>> {
        let t0 = Utc::now();
        let conv = Conversation::new("Branch Export");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);

        let mut root = Message::user(conv_id, None, "Prompt");
        root.created_at = t0;
        let root_id = tree.insert_message(root)?;

        // Insert later reply first, then earlier reply second; deterministic order
        // must place earlier reply at branch 1 of 2 and later reply at branch 2 of 2.
        let mut later = Message::assistant(
            conv_id,
            Some(root_id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "Later reply",
            MessageStatus::Complete,
        );
        later.created_at = t0 + Duration::seconds(20);
        let _later_id = tree.insert_message(later)?;

        let mut earlier = Message::assistant(
            conv_id,
            Some(root_id),
            ProviderKind::OpenAi,
            "gpt-4.1",
            "Earlier reply",
            MessageStatus::Complete,
        );
        earlier.created_at = t0 + Duration::seconds(10);
        let _earlier_id = tree.insert_message(earlier)?;

        // Active leaf is `earlier`, which is sorted as branch 1 of 2.
        let md = export_conversation_markdown(&tree);
        assert!(md.contains("1 branch point on the exported path"));
        assert!(md.contains("branch 1 of 2"));
        assert!(md.contains("Earlier reply"));
        Ok(())
    }
}
