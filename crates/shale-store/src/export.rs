//! Conversation export to Markdown and JSON. [`crate::export_html`] writes HTML.
//!
//! Exports contain conversation content only: they never include API keys or
//! MCP secrets (those never enter the database), and Markdown omits attachment
//! payloads, listing attachment names only. JSON includes attachment payloads
//! but never where a file was stored locally, and only the host of a fetched
//! URL. Local Knowledge sources are named by folder and path below that folder,
//! web sources by title and host; only JSON includes their short excerpts.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize, Serializer};
use shale_core::{
    Conversation, ConversationId, ConversationTree, KnowledgeCitation, Message, MessageStatus,
    ModelParams, ReplyRating, Role, StreamErrorKind,
};

use crate::error::{StoreError, StoreResult};
use crate::importers::{
    MAX_SHALE_JSON_IMPORT_BYTES, shale_json_import_obstacle, update_fence_state,
};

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

/// A chat as a file may hold it: without its model and parameters, except that it must stay on
/// the computer or the local network.
#[derive(Serialize, Deserialize)]
pub(crate) struct PortableConversation {
    #[serde(flatten)]
    conversation: Conversation,
    /// See [`ModelParams::local_only`]. Missing in files of older versions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    local_only: bool,
}

impl PortableConversation {
    /// Provider IDs only mean something on this machine, an address can name a server in the
    /// user's network, and the system prompt may be private.
    pub(crate) fn new(conversation: Conversation, local_only: bool) -> Self {
        Self {
            conversation: Conversation {
                model_binding: None,
                model_params: None,
                ..conversation
            },
            local_only,
        }
    }

    pub(crate) fn id(&self) -> ConversationId {
        self.conversation.id
    }

    /// The chat without a model and parameters of the file, which must not bring a hidden system
    /// prompt with it or choose where the chat is sent. If it must stay local, it has parameters
    /// that say only this. [`crate::importers::persist_tree_tx`] takes over nothing else.
    pub(crate) fn into_conversation(self) -> Conversation {
        Conversation {
            model_binding: None,
            model_params: self.local_only.then(|| ModelParams {
                local_only: true,
                ..ModelParams::default()
            }),
            ..self.conversation
        }
    }
}

#[derive(Serialize)]
struct JsonExportRef<'a> {
    format: &'static str,
    version: u32,
    conversation: PortableConversation,
    messages: Vec<PortableMessage<'a>>,
}

/// Returns `message` with the source of every attachment and citation made safe to
/// share, and without the search services of its tool calls.
///
/// Conversations saved by older versions, and the exports they wrote, can still
/// hold absolute file paths and secret URLs, so neither an export nor an import
/// can rely on ingestion having removed them. A search service can name the host
/// of the user's own SearXNG instance, and only a waiting call needs it.
pub(crate) fn redact_private_details(message: &Message) -> Cow<'_, Message> {
    let citations = KnowledgeCitation::portable_list(&message.citations);
    let has_private_error_url = matches!(
        message.error_kind,
        Some(StreamErrorKind::Unreachable {
            base_url: Some(_),
            ..
        })
    );
    if citations == message.citations
        && !has_private_error_url
        && message
            .attachments
            .iter()
            .all(|att| att.is_source_redacted() && att.blob_sha256.is_none())
        && message.tool_calls.iter().all(|c| c.destination.is_none())
    {
        return Cow::Borrowed(message);
    }
    // Attachment payloads can be large, so the copy is made only when needed.
    let mut message = message.clone();
    for attachment in &mut message.attachments {
        attachment.redact_source();
        attachment.blob_sha256 = None;
    }
    message.citations = citations;
    for call in &mut message.tool_calls {
        call.destination = None;
    }
    if let Some(StreamErrorKind::Unreachable { base_url, .. }) = &mut message.error_kind {
        *base_url = None;
    }
    Cow::Owned(message)
}

/// Lists the sources of a reply: a Local Knowledge passage as
/// ``- [1] `docs/guide/setup.md:12-48` ``, a web page as
/// ``- [2] `Title` <https://example.com>``. Excerpts are left out, as attachment
/// contents are.
fn markdown_sources(message: &Message) -> Option<String> {
    let citations = KnowledgeCitation::portable_list(&message.citations);
    if citations.is_empty() {
        return None;
    }
    let mut list = String::from("**Sources**\n");
    for cite in &citations {
        let index = cite.citation_index;
        if let Some(url) = &cite.url {
            let title = cite.relative_path.replace('`', "'");
            let _ = write!(list, "\n- [{index}] `{title}` <{url}>");
            continue;
        }
        let file = format!("{}/{}", cite.folder_name, cite.relative_path).replace('`', "'");
        let _ = write!(list, "\n- [{index}] `{file}:{}", cite.start_line);
        if cite.end_line != cite.start_line {
            let _ = write!(list, "-{}", cite.end_line);
        }
        list.push('`');
    }
    Some(list)
}

/// Serializes a message through [`redact_private_details`], so that a copy
/// lives only while this one message is written.
struct PortableMessage<'a> {
    message: &'a Message,
    rating: Option<&'a ReplyRating>,
}

/// Fields of one exported message. `rating` is optional: only rated replies have it,
/// and older exports without it still parse cleanly.
#[derive(Serialize)]
struct PortableMessageFields<'a> {
    #[serde(flatten)]
    message: &'a Message,
    #[serde(skip_serializing_if = "Option::is_none")]
    rating: Option<&'a ReplyRating>,
}

impl Serialize for PortableMessage<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PortableMessageFields {
            message: &redact_private_details(self.message),
            rating: self.rating,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
struct ImportedMessage {
    #[serde(flatten)]
    message: Message,
    #[serde(default)]
    rating: Option<ReplyRating>,
}

#[derive(Deserialize)]
struct JsonExportOwned {
    format: String,
    version: u32,
    conversation: PortableConversation,
    messages: Vec<ImportedMessage>,
}

/// Whether `message` is eligible to carry a persisted reply rating.
fn message_accepts_rating(message: &Message) -> bool {
    message.role == Role::Assistant
        && !message.status.is_in_progress()
        && message.provider_id.is_some()
        && message.model_id.as_deref().is_some_and(|id| !id.is_empty())
}

fn sorted_messages(tree: &ConversationTree) -> Vec<&Message> {
    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    messages
}

/// Exports the full tree (every branch) as pretty-printed JSON.
///
/// The output round-trips through [`parse_conversation_json`] (including optional
/// per-message `rating` entries), except that local attachment paths are left out
/// and the URLs of attachments and web sources are reduced to their host.
///
/// The model and system prompt the chat continues with are left out too: provider IDs only mean
/// something on this machine, and the prompt may be private. Only [`ModelParams::local_only`] is
/// kept, so that an import does not send a private chat to a hosted service.
///
/// A conversation too large to import again is refused with
/// [`StoreError::ExportTooLarge`] or [`StoreError::ExportNotImportable`], so an
/// export never turns out to be unusable when it is needed.
pub fn export_conversation_json(tree: &ConversationTree) -> StoreResult<String> {
    let conversation = tree.conversation().clone();
    let local_only = conversation
        .model_params
        .as_ref()
        .is_some_and(|params| params.local_only);
    let export = JsonExportRef {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        conversation: PortableConversation::new(conversation, local_only),
        messages: sorted_messages(tree)
            .into_iter()
            .map(|message| PortableMessage {
                message,
                rating: tree.rating(message.id),
            })
            .collect(),
    };
    let json = serde_json::to_string_pretty(&export)?;
    ensure_importable_size(json.len(), MAX_SHALE_JSON_IMPORT_BYTES)?;
    if let Some(reason) = shale_json_import_obstacle(&json, tree.len()) {
        return Err(StoreError::ExportNotImportable { reason });
    }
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
    let mut messages = Vec::with_capacity(parsed.messages.len());
    let mut ratings = Vec::new();
    for ImportedMessage {
        mut message,
        rating,
    } in parsed.messages
    {
        for attachment in &mut message.attachments {
            attachment.blob_sha256 = None;
        }
        if let Some(rating) = rating
            && message_accepts_rating(&message)
        {
            let note = rating.note.as_deref().map(shale_core::clean_outside_text);
            ratings.push((message.id, ReplyRating::new(rating.thumb, note.as_deref())));
        }
        messages.push(message);
    }
    let mut tree =
        ConversationTree::from_messages(parsed.conversation.into_conversation(), messages)?;
    for (message_id, rating) in ratings {
        tree.set_rating(message_id, Some(rating));
    }
    Ok(tree)
}

fn role_heading(role: Role) -> &'static str {
    match role {
        Role::System => "System",
        Role::User => "User",
        Role::Assistant => "Assistant",
        Role::Tool => "Tool",
    }
}

pub(crate) fn sanitize_markdown_heading(raw: &str) -> String {
    raw.split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Expands tabs to the next multiple of four columns, as CommonMark does when
/// it measures indentation, so that byte offsets into the structural prefix of
/// the line equal columns.
fn expand_tabs(line: &str) -> String {
    let mut expanded = String::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\t' {
            expanded.push_str(&"    "[expanded.len() % 4..]);
        } else {
            expanded.push(ch);
        }
    }
    expanded
}

fn indent_width(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Whether `line` is a horizontal rule. `* * *` is one, not nested list items.
fn is_thematic_break(line: &str) -> bool {
    let mut chars = line.chars().filter(|ch| *ch != ' ');
    let Some(first @ ('-' | '*' | '_')) = chars.next() else {
        return false;
    };
    indent_width(line) < 4 && chars.clone().count() >= 2 && chars.all(|ch| ch == first)
}

fn is_atx_heading(line: &str) -> bool {
    let text = line.trim_start_matches(' ');
    let after_hashes = text.trim_start_matches('#');
    indent_width(line) < 4
        && (1..=6).contains(&(text.len() - after_hashes.len()))
        && (after_hashes.is_empty() || after_hashes.starts_with(' '))
}

/// Returns the column where the text of a list item starting on `line` begins.
///
/// `interrupts_paragraph` means that `line` directly follows paragraph text of
/// the same container, where only a non-empty item that is a bullet or is
/// numbered 1 can start a list.
fn list_item_text_column(line: &str, interrupts_paragraph: bool) -> Option<usize> {
    let indent = indent_width(line);
    if indent >= 4 || is_thematic_break(line) {
        return None;
    }
    let unindented = &line[indent..];
    let digits = unindented.bytes().take_while(u8::is_ascii_digit).count();
    let after_marker = match digits {
        0 => unindented.strip_prefix(['-', '*', '+'])?,
        1..=9 => unindented[digits..].strip_prefix(['.', ')'])?,
        _ => return None,
    };
    let marker_end = line.len() - after_marker.len();
    if after_marker.trim().is_empty() {
        return (!interrupts_paragraph).then_some(marker_end + 1);
    }
    if interrupts_paragraph && digits > 0 && unindented[..digits].parse() != Ok(1) {
        return None;
    }
    match indent_width(after_marker) {
        0 => None,
        spaces @ 1..=4 => Some(marker_end + spaces),
        // The item starts with an indented code block.
        _ => Some(marker_end + 1),
    }
}

/// The paragraph that the next line of a message could continue.
#[derive(Clone, Copy, PartialEq)]
enum OpenParagraph {
    None,
    /// Text directly in the innermost list item, or outside any list.
    Direct,
    /// Text in a block quote. Any list item can follow it, because the list
    /// starts outside the quote and does not interrupt the paragraph.
    Quoted,
}

/// Returns the line that closes the code fence `text` leaves open, if any.
///
/// A reply that was stopped or cut off by a token limit often ends inside a
/// fence. Left open, it would swallow the rest of the document in a viewer.
///
/// A fence inside a list item also ends where the item does. Adding a line for
/// such a fence would open a new code block instead of closing one, so this
/// follows the CommonMark rules for which list items each line belongs to.
fn missing_fence_close(text: &str) -> Option<String> {
    // Text columns of the open list items, outermost first.
    let mut items: Vec<usize> = Vec::new();
    // The open fence belongs to the innermost open item.
    let mut fence: Option<(char, usize)> = None;
    let mut fence_indent = 0;
    // A line can continue this without being indented to the text column.
    let mut paragraph = OpenParagraph::None;
    // Whether the previous line was a list marker without any text.
    let mut item_is_empty = false;

    for line in text.lines() {
        let line = expand_tabs(line);
        if line.trim().is_empty() {
            // An item can start with at most one blank line.
            if std::mem::take(&mut item_is_empty) {
                items.pop();
            }
            paragraph = OpenParagraph::None;
            continue;
        }
        item_is_empty = false;

        let indent = indent_width(&line);
        let continued = items.iter().take_while(|column| indent >= **column).count();
        let mut column = continued.checked_sub(1).map_or(0, |last| items[last]);
        if continued < items.len() {
            let rest = &line[column..];
            let starts_block = update_fence_state(rest, &mut None)
                || is_atx_heading(rest)
                || is_thematic_break(rest)
                || (indent - column < 4 && rest.trim_start().starts_with('>'))
                || list_item_text_column(rest, false).is_some();
            if paragraph != OpenParagraph::None && !starts_block {
                continue;
            }
            items.truncate(continued);
            fence = None;
            paragraph = OpenParagraph::None;
        }

        if fence.is_some() {
            update_fence_state(&line[column..], &mut fence);
            continue;
        }

        while let Some(text_column) =
            list_item_text_column(&line[column..], paragraph == OpenParagraph::Direct)
        {
            paragraph = OpenParagraph::None;
            column += text_column;
            items.push(column);
            if column >= line.len() {
                item_is_empty = true;
                break;
            }
        }
        let rest = line.get(column..).unwrap_or("");
        if update_fence_state(rest, &mut fence) {
            fence_indent = column + indent_width(rest);
            paragraph = OpenParagraph::None;
        } else if rest.trim().is_empty()
            || is_atx_heading(rest)
            || is_thematic_break(rest)
            // Deeper indentation is code, unless it continues a paragraph.
            || (paragraph == OpenParagraph::None && indent_width(rest) >= 4)
        {
            paragraph = OpenParagraph::None;
        } else if indent_width(rest) < 4 && rest.trim_start().starts_with('>') {
            paragraph = OpenParagraph::Quoted;
        } else if paragraph == OpenParagraph::None {
            paragraph = OpenParagraph::Direct;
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
            .map(|a| sanitize_markdown_heading(&a.redacted_name()))
            .collect();
        trailers.push(format!("_Attachments: {}_", names.join(", ")));
    }
    trailers.extend(markdown_sources(msg));
    for call in &msg.tool_calls {
        trailers.push(format!(
            "_Tool call: `{}` on `{}`_",
            sanitize_markdown_heading(&call.tool_name),
            sanitize_markdown_heading(&call.server_id)
        ));
    }
    match &msg.status {
        MessageStatus::Cancelled => trailers.push("_(generation cancelled)_".to_owned()),
        MessageStatus::EndedEarly(reason) => trailers.push(format!(
            "_({})_",
            sanitize_markdown_heading(&reason.notice())
        )),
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

    #[test]
    fn markdown_export_marks_replies_cut_off_by_the_output_limit() -> StoreResult<()> {
        let conv = Conversation::new("Truncated Export");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        tree.insert_message(Message::assistant(
            conv_id,
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            "Half an ans",
            MessageStatus::EndedEarly(shale_core::StopReason::OutputLimit),
        ))?;
        let md = export_conversation_markdown(&tree);
        assert!(md.contains("_(Stopped: output limit reached)_"));
        Ok(())
    }

    #[test]
    fn markdown_export_marks_replies_stopped_by_a_safety_filter() -> StoreResult<()> {
        let conv = Conversation::new("Blocked Export");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        tree.insert_message(Message::assistant(
            conv_id,
            None,
            ProviderKind::Google,
            "gemini-2.5-pro",
            "Here is how",
            MessageStatus::EndedEarly(shale_core::StopReason::ContentFilter {
                provider_reason: "SAFETY".into(),
            }),
        ))?;
        let md = export_conversation_markdown(&tree);
        assert!(md.contains("_(Stopped by the provider's safety filter (SAFETY))_"));
        Ok(())
    }

    #[test]
    fn parse_conversation_json_round_trips_ratings_and_handles_legacy_json()
    -> Result<(), Box<dyn std::error::Error>> {
        use shale_core::{MAX_RATING_NOTE_CHARS, Thumb};

        let conv = Conversation::new("Rated JSON");
        let conv_id = conv.id;
        let mut tree = ConversationTree::new(conv);
        let q_id = tree.insert_message(Message::user(conv_id, None, "Question"))?;
        let r1_id = tree.insert_message(Message::assistant(
            conv_id,
            Some(q_id),
            ProviderKind::OpenAi,
            "gpt-4o",
            "Answer 1",
            MessageStatus::Complete,
        ))?;
        let r2_id = tree.insert_message(Message::assistant(
            conv_id,
            Some(q_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4",
            "Answer 2",
            MessageStatus::Complete,
        ))?;
        let r3_id = tree.insert_message(Message::assistant(
            conv_id,
            Some(q_id),
            ProviderKind::Google,
            "gemini-2.5-pro",
            "Unrated answer",
            MessageStatus::Complete,
        ))?;

        let up_no_note = ReplyRating::new(Thumb::Up, None);
        let down_with_note = ReplyRating::new(Thumb::Down, Some("Wrong units"));
        tree.set_rating(r1_id, Some(up_no_note.clone()));
        tree.set_rating(r2_id, Some(down_with_note.clone()));

        let json = export_conversation_json(&tree)?;
        let parsed = parse_conversation_json(&json)?;
        assert_eq!(parsed.rating(q_id), None);
        assert_eq!(parsed.rating(r1_id), Some(&up_no_note));
        assert_eq!(parsed.rating(r2_id), Some(&down_with_note));
        assert_eq!(parsed.rating(r3_id), None);
        assert_eq!(export_conversation_json(&parsed)?, json);

        // Older exports without `rating` fields, or with explicit `rating: null`, still parse cleanly.
        let mut legacy: serde_json::Value = serde_json::from_str(&json)?;
        if let Some(messages) = legacy["messages"].as_array_mut() {
            for message in messages {
                if let Some(obj) = message.as_object_mut() {
                    if obj.get("id") == Some(&serde_json::json!(r1_id.to_string())) {
                        obj.remove("rating");
                    } else if obj.get("id") == Some(&serde_json::json!(r2_id.to_string())) {
                        obj.insert("rating".into(), serde_json::Value::Null);
                    }
                }
            }
        }
        let legacy_parsed = parse_conversation_json(&serde_json::to_string(&legacy)?)?;
        assert_eq!(legacy_parsed.rating(r1_id), None);
        assert_eq!(legacy_parsed.rating(r2_id), None);
        assert_eq!(legacy_parsed.len(), 4);

        // Crafted exports: sanitize blank/overlong notes and ignore ratings on non-rateable messages.
        let mut crafted: serde_json::Value = serde_json::from_str(&json)?;
        let overlong = format!("  {}  ", "é".repeat(MAX_RATING_NOTE_CHARS + 25));
        if let Some(messages) = crafted["messages"].as_array_mut() {
            for message in messages {
                if let Some(obj) = message.as_object_mut() {
                    if obj.get("id") == Some(&serde_json::json!(q_id.to_string())) {
                        obj.insert("rating".into(), serde_json::json!({"thumb": "up"}));
                    } else if obj.get("id") == Some(&serde_json::json!(r1_id.to_string())) {
                        obj.insert(
                            "rating".into(),
                            serde_json::json!({"thumb": "up", "note": "  \n\t  "}),
                        );
                    } else if obj.get("id") == Some(&serde_json::json!(r2_id.to_string())) {
                        obj.insert(
                            "rating".into(),
                            serde_json::json!({"thumb": "down", "note": overlong}),
                        );
                    } else if obj.get("id") == Some(&serde_json::json!(r3_id.to_string())) {
                        obj.insert("status".into(), serde_json::json!({"status": "streaming"}));
                        obj.insert(
                            "rating".into(),
                            serde_json::json!({"thumb": "up", "note": "forged"}),
                        );
                    }
                }
            }
        }
        let crafted_parsed = parse_conversation_json(&serde_json::to_string(&crafted)?)?;
        assert_eq!(crafted_parsed.rating(q_id), None);
        assert_eq!(
            crafted_parsed.rating(r1_id),
            Some(&ReplyRating {
                thumb: Thumb::Up,
                note: None,
            })
        );
        let truncated = crafted_parsed
            .rating(r2_id)
            .and_then(|r| r.note.as_deref())
            .unwrap_or("");
        assert_eq!(truncated.chars().count(), MAX_RATING_NOTE_CHARS);
        assert_eq!(crafted_parsed.rating(r3_id), None);
        Ok(())
    }
}
