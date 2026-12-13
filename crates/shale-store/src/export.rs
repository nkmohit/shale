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

/// Format marker written into JSON exports.
pub const EXPORT_FORMAT: &str = "shale.conversation";
/// Current JSON export schema version.
pub const EXPORT_VERSION: u32 = 1;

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
/// The output round-trips through [`parse_conversation_json`].
pub fn export_conversation_json(tree: &ConversationTree) -> StoreResult<String> {
    let export = JsonExportRef {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        conversation: tree.conversation(),
        messages: sorted_messages(tree),
    };
    Ok(serde_json::to_string_pretty(&export)?)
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
    let title = conv.title.trim();
    let _ = writeln!(
        out,
        "# {}\n",
        if title.is_empty() { "Untitled" } else { title }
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

    let branch_points = path.iter().filter(|m| tree.siblings(m.id).1 > 1).count();
    if branch_points > 0 {
        let _ = writeln!(
            out,
            "\n> **Branches:** this conversation has {branch_points} branch point{} on the exported path. \
             Only the active branch is included below; alternatives are omitted.",
            if branch_points == 1 { "" } else { "s" }
        );
    }
    out.push_str("\n---\n");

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
    let (idx, total, _) = tree.siblings(msg.id);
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

    if !msg.attachments.is_empty() {
        let names: Vec<&str> = msg.attachments.iter().map(|a| a.name.as_str()).collect();
        let _ = writeln!(out, "_Attachments: {}_\n", names.join(", "));
    }
    for call in &msg.tool_calls {
        let _ = writeln!(
            out,
            "_Tool call: `{}` on `{}`_\n",
            call.tool_name, call.server_id
        );
    }
    match &msg.status {
        MessageStatus::Cancelled => out.push_str("_(generation cancelled)_\n\n"),
        MessageStatus::Error(e) => {
            let _ = writeln!(out, "_(generation failed: {e})_\n");
        }
        _ => {}
    }
    if let Some(usage) = msg.usage {
        let _ = writeln!(
            out,
            "_Tokens: {} in / {} out_\n",
            usage.input_tokens, usage.output_tokens
        );
    }
}
