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
use crate::importers::update_fence_state;

/// Format marker written into JSON exports.
pub const EXPORT_FORMAT: &str = "shale.conversation";
/// Current JSON export schema version.
pub const EXPORT_VERSION: u32 = 1;
/// Document marker of version 2 Markdown exports, which delimit only the
/// trailers. No longer written, but [`crate::importers`] still reads it.
pub(crate) const MARKDOWN_V2_EXPORT_MARKER: &str = "<!-- shale:markdown v=2 -->";
/// Opening HTML comment marker delimiting Shale-generated Markdown export trailers.
pub(crate) const MARKDOWN_META_START: &str = "<!-- shale:meta:start -->";
/// Closing HTML comment marker delimiting Shale-generated Markdown export trailers.
pub(crate) const MARKDOWN_META_END: &str = "<!-- shale:meta:end -->";

/// HTML comment markers of a version 3 Markdown export.
///
/// Message text is written verbatim between these markers, so nothing inside a
/// message (role-like headings, code fences, `</details>`) can be mistaken for
/// document structure. As with a MIME boundary, every marker carries a number
/// chosen so that no exported message contains it, which keeps this true even
/// when a message quotes another Shale export.
pub(crate) struct MarkdownMarkers {
    boundary: u64,
}

impl MarkdownMarkers {
    /// Picks the smallest boundary that appears in none of `bodies`.
    fn for_bodies<'a>(bodies: impl Iterator<Item = &'a str>) -> Self {
        let mut used: BTreeSet<u64> = BTreeSet::new();
        for body in bodies {
            for (idx, prefix) in body.match_indices("shale:") {
                let rest = &body[idx + prefix.len()..];
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                if rest[digits..].starts_with(':')
                    && let Ok(boundary) = rest[..digits].parse()
                {
                    used.insert(boundary);
                }
            }
        }
        let boundary = (0..).find(|n| !used.contains(n)).unwrap_or(u64::MAX);
        Self { boundary }
    }

    /// Parses the document marker written by [`Self::document`].
    pub(crate) fn from_document_marker(line: &str) -> Option<Self> {
        let boundary = line
            .strip_prefix("<!-- shale:markdown v=3 boundary=")?
            .strip_suffix(" -->")?
            .parse()
            .ok()?;
        Some(Self { boundary })
    }

    fn document(&self) -> String {
        format!("<!-- shale:markdown v=3 boundary={} -->", self.boundary)
    }

    fn marker(&self, label: &str) -> String {
        format!("<!-- shale:{}:{label} -->", self.boundary)
    }

    /// Starts a turn. The heading that follows it is for human readers and
    /// supplies the model id.
    pub(crate) fn turn(&self, role: Role) -> String {
        let role = role_heading(role).to_ascii_lowercase();
        self.marker(&format!("turn role={role}"))
    }

    /// Opens the reasoning text. `fenced` means that the exporter wrapped the
    /// text in a code fence, whose two lines are not part of the reasoning.
    pub(crate) fn reasoning_start(&self, fenced: bool) -> String {
        self.marker(if fenced {
            "reasoning fenced"
        } else {
            "reasoning"
        })
    }

    pub(crate) fn reasoning_end(&self) -> String {
        self.marker("/reasoning")
    }

    /// Opens the message content. `fence_closed` means that the exporter added
    /// a final line closing a code fence that the message left open.
    pub(crate) fn content_start(&self, fence_closed: bool) -> String {
        self.marker(if fence_closed {
            "content fence-closed"
        } else {
            "content"
        })
    }

    pub(crate) fn content_end(&self) -> String {
        self.marker("/content")
    }
}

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

/// Splits a list item line into its text and the column where that text starts.
fn split_list_marker(line: &str) -> Option<(&str, usize)> {
    let unindented = line.trim_start_matches(' ');
    let digits = unindented.bytes().take_while(u8::is_ascii_digit).count();
    let after_marker = if digits == 0 {
        unindented.strip_prefix(['-', '*', '+'])?
    } else {
        unindented[digits..].strip_prefix(['.', ')'])?
    };
    let text = after_marker.trim_start_matches(' ');
    (text.len() < after_marker.len()).then(|| (text, line.len() - text.len()))
}

/// Returns the line that closes the code fence `text` leaves open, if any.
///
/// A reply that was stopped or cut off by a token limit often ends inside a
/// fence. Left open, it would swallow the rest of the document in a viewer.
fn missing_fence_close(text: &str) -> Option<String> {
    let mut fence: Option<(char, usize)> = None;
    let mut fence_indent = 0;
    // A fence opened on a list item's own line (`- ```sh`), with the item's
    // text column. Its closing line must not be taken for a new opening fence,
    // and it needs no repair because the fence ends with the list item.
    let mut item_fence: Option<((char, usize), usize)> = None;

    for line in text.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if let Some((state, text_column)) = item_fence.take()
            && (line.trim().is_empty() || indent >= text_column)
        {
            let mut state = Some(state);
            update_fence_state(line.get(text_column..).unwrap_or(""), &mut state);
            item_fence = state.map(|state| (state, text_column));
            continue;
        }
        let was_open = fence.is_some();
        if !was_open && let Some((item_text, text_column)) = split_list_marker(line) {
            let mut state = None;
            update_fence_state(item_text, &mut state);
            item_fence = state.map(|state| (state, text_column));
            continue;
        }
        update_fence_state(line, &mut fence);
        if !was_open && fence.is_some() {
            fence_indent = indent;
        }
    }

    // Repeating the opening indentation closes the fence inside a list item
    // too, where an unindented line would end the item and open a new fence.
    fence.map(|(ch, len)| " ".repeat(fence_indent) + &ch.to_string().repeat(len))
}

/// Whether `text` has anything a Markdown viewer could treat as raw HTML, such
/// as a `</details>` that would close the reasoning block early.
fn may_contain_html(text: &str) -> bool {
    text.as_bytes().windows(2).any(|pair| {
        pair[0] == b'<' && (pair[1].is_ascii_alphabetic() || matches!(pair[1], b'/' | b'!' | b'?'))
    })
}

/// Returns a backtick fence longer than every run of backticks in `text`.
fn enclosing_fence(text: &str) -> String {
    let longest_run = text
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    "`".repeat((longest_run + 1).max(3))
}

/// Exports the active branch as readable Markdown.
///
/// The header lists models used and timestamps. When the conversation has
/// alternative branches, a note says only the active branch is included and
/// each message that has siblings is labelled with its position (`branch 2 of 3`).
///
/// Invisible HTML comments delimit each turn so that importing the file
/// restores the same turns, content, and reasoning.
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
    let markers = MarkdownMarkers::for_bodies(
        path.iter()
            .flat_map(|m| [Some(m.content.as_str()), m.reasoning.as_deref()])
            .flatten(),
    );
    let _ = writeln!(out, "\n---\n{}", markers.document());

    for msg in path {
        out.push('\n');
        write_message(&mut out, tree, msg, &markers);
    }
    out
}

fn write_message(
    out: &mut String,
    tree: &ConversationTree,
    msg: &Message,
    markers: &MarkdownMarkers,
) {
    let mut heading = role_heading(msg.role).to_owned();
    if let Some(model) = &msg.model_id {
        let _ = write!(heading, " · {model}");
    }
    let (idx, total, _) = tree.sibling_slice(msg.id);
    if total > 1 {
        let _ = write!(heading, " — branch {} of {total}", idx + 1);
    }
    let _ = writeln!(out, "{}\n## {heading}\n", markers.turn(msg.role));

    if let Some(reasoning) = msg.reasoning.as_deref().filter(|r| !r.trim().is_empty()) {
        // Reasoning normally renders as Markdown. It is fenced only when it
        // could otherwise break out of the collapsible block.
        let fence = (may_contain_html(reasoning) || missing_fence_close(reasoning).is_some())
            .then(|| enclosing_fence(reasoning));
        out.push_str("<details>\n<summary>Reasoning</summary>\n\n");
        let _ = writeln!(out, "{}", markers.reasoning_start(fence.is_some()));
        if let Some(fence) = &fence {
            let _ = writeln!(out, "{fence}text");
        }
        let _ = writeln!(out, "{reasoning}");
        if let Some(fence) = &fence {
            let _ = writeln!(out, "{fence}");
        }
        let _ = writeln!(out, "{}\n\n</details>\n", markers.reasoning_end());
    }

    let fence_close = missing_fence_close(&msg.content);
    let _ = writeln!(out, "{}", markers.content_start(fence_close.is_some()));
    let _ = writeln!(out, "{}", msg.content);
    if let Some(fence_close) = &fence_close {
        let _ = writeln!(out, "{fence_close}");
    }
    let _ = writeln!(out, "{}\n", markers.content_end());

    let mut trailers: Vec<String> = Vec::new();
    if fence_close.is_some() {
        trailers.push("_(message truncated inside a code block)_".to_owned());
    }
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
        _ => {}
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
