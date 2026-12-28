//! Conversation export to one HTML file for people who do not have Shale.
//!
//! The file must be safe to open and work without a network, whatever a message contains:
//!
//! - Text from the conversation reaches the output only through [`Page::text`], [`Page::code`] or
//!   [`push_attribute`], which escape it. Markdown is parsed first and the elements are
//!   written from the parsed document, so the raw HTML of a message shows as text.
//! - Nothing loads by itself. Pictures are `data:` addresses made from attachments, there is
//!   no script, and a content security policy forbids everything else as a second barrier.
//! - Links only open `http`, `https` and `mailto` addresses.
//! - A message cannot stop the export or make it very large. Text that the Markdown parser
//!   cannot handle quickly and safely goes into the file as plain text, see [`parser_load`].

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::LazyLock;

use markdown::mdast::{AlignKind, Node};
use sha2::{Digest as _, Sha256};
use shale_core::markdown::{MarkdownBlockKind, RichBlock, split_finished_rich_blocks};
use shale_core::math::{find_math_spans, math_source_without_quote_markers, render_latex_unicode};
use shale_core::mermaid::{LayoutEdge, LayoutGraph, NodeShape, parse_and_layout_mermaid};
use shale_core::theme::{RgbaColor, ShaleThemeTokens};
use shale_core::{
    Attachment, AttachmentKind, ConversationTree, HtmlExportOptions, KnowledgeCitation, Message,
    MessageId, MessageStatus, RedactionCounts, Role, ToolApprovalState, ToolCallRecord,
    catch_expected_panic, decode_base64_utf8, encode_base64,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

use crate::export::{redact_private_details, sanitize_markdown_heading};
use crate::redaction::redact_text;

/// Largest picture that is embedded, as base64 text.
const MAX_IMAGE_BASE64: usize = 8 * 1024 * 1024;
/// Largest total of embedded pictures, so that the file stays easy to send.
const MAX_IMAGES_BASE64: usize = 32 * 1024 * 1024;
/// Longest text attachment that is shown in full.
const MAX_ATTACHMENT_TEXT: usize = 256 * 1024;

/// Longest message that is parsed as Markdown. Longer ones are shown as plain text.
const MAX_MARKDOWN_BYTES: usize = 512 * 1024;
/// Deepest nesting of quotes, lists and emphasis that is shown.
const MAX_MARKDOWN_DEPTH: usize = 48;
/// Most containers (quotes, list items and footnotes) within one another, and most emphasis
/// markers in one paragraph, that reach the parser. It builds a tree as deep as the text asks
/// for, and even dropping a very deep tree exhausts the stack.
const MAX_CONTAINERS: usize = 100;
const MAX_EMPHASIS_MARKERS: usize = 4_000;
/// Most work for one message and for one export, in the unit of [`ParserLoad::work`]. A usual
/// message needs less than a thousandth of the first.
const MAX_MESSAGE_WORK: usize = 256 * 1024 * 1024;
const MAX_EXPORT_WORK: usize = 16 * MAX_MESSAGE_WORK;
/// Most HTML for one message: this much, and this many times the length of its text. Links can
/// repeat one long address many times, so the length of a message alone limits nothing.
const MIN_OUTPUT_LIMIT: usize = 1024 * 1024;
const MAX_OUTPUT_GROWTH: usize = 16;

/// Longest code block, longest line, and total amount of code that get colors.
const MAX_COLORED_BLOCK: usize = 32 * 1024;
const MAX_COLORED_LINE: usize = 1_000;
const MAX_COLORED_TOTAL: usize = 256 * 1024;

/// Start and end of the mark that stands for a formula while the Markdown parser reads the text,
/// because the parser would take `_` and `*` in a formula for emphasis. Both are private use
/// characters. A message can contain them too, so [`new_math_mark`] adds a random part.
const MATH_START: char = '\u{E000}';
const MATH_END: char = '\u{E001}';

/// Removes private details, such as the place and the camera, from a picture in base64. Returns
/// `None` if there was nothing to remove, or the reason why the picture cannot be cleaned, which
/// completes the sentence "not included: ...".
pub type CleanPicture<'a> = &'a dyn Fn(&str) -> Result<Option<String>, String>;

/// A finished export.
#[derive(Debug, Clone)]
pub struct HtmlExport {
    pub html: String,
    /// What redaction replaced in `html`. All zero if redaction was off.
    pub redactions: RedactionCounts,
}

/// Exports the active branch, or every branch, as one self-contained HTML file.
///
/// `system_prompt` holds the instructions that the conversation uses: those of its folder, then
/// its prompt. It is used only if `options` include the system prompt. Every picture goes through `clean_picture` before it is embedded.
#[must_use]
pub fn export_conversation_html(
    tree: &ConversationTree,
    system_prompt: Option<&str>,
    options: &HtmlExportOptions,
    clean_picture: CleanPicture<'_>,
) -> HtmlExport {
    let mut page = Page::new(options, clean_picture);
    let conversation = tree.conversation();
    let title = page.redact(&sanitize_markdown_heading(&conversation.title));
    let title = if title.is_empty() {
        "Untitled".to_owned()
    } else {
        title
    };

    if let Some(prompt) = system_prompt.filter(|prompt| !prompt.trim().is_empty()) {
        if options.system_prompt {
            page.out.push_str(
                "<details class=\"box\"><summary>System prompt</summary><div class=\"text\">",
            );
            page.markdown(prompt);
            page.out.push_str("</div></details>\n");
        } else {
            page.left_out.insert(LeftOut::SystemPrompt);
        }
    }

    let active = tree.current_active_path();
    for message in &active {
        page.message(tree, message);
    }
    let branches = other_branches(tree, &active);
    if options.all_branches {
        for branch in &branches {
            page.branch_heading(branch);
            for message in branch {
                page.message(tree, message);
            }
        }
    }

    page.finish(&title, conversation, branches.len())
}

/// Returns the title that the export shows, for the name of the file.
#[must_use]
pub fn html_export_title(tree: &ConversationTree, options: &HtmlExportOptions) -> String {
    let title = &tree.conversation().title;
    if options.redact {
        redact_text(title, &mut RedactionCounts::default())
    } else {
        title.clone()
    }
}

/// Returns the messages that are not on the active branch, as one list for each branch end.
/// Every message is in one list only, so a list can start in the middle of a conversation.
fn other_branches<'a>(tree: &'a ConversationTree, active: &[&'a Message]) -> Vec<Vec<&'a Message>> {
    let mut shown: HashSet<MessageId> = active.iter().map(|message| message.id).collect();
    let mut ends: Vec<&Message> = tree
        .all_messages()
        .filter(|message| {
            !shown.contains(&message.id) && tree.children_of(Some(message.id)).is_empty()
        })
        .collect();
    ends.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let mut branches = Vec::with_capacity(ends.len());
    for end in ends {
        let mut branch = Vec::new();
        let mut next = Some(end);
        while let Some(message) = next.filter(|message| shown.insert(message.id)) {
            branch.push(message);
            next = message.parent_id.and_then(|parent| tree.get(parent));
        }
        branch.reverse();
        branches.push(branch);
    }
    branches
}

/// Content that the conversation has but the sender did not include.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LeftOut {
    SystemPrompt,
    Reasoning,
    ToolCalls,
    Attachments,
}

impl LeftOut {
    const fn label(self) -> &'static str {
        match self {
            Self::SystemPrompt => "system prompt",
            Self::Reasoning => "reasoning",
            Self::ToolCalls => "tool calls and results",
            Self::Attachments => "attachments",
        }
    }
}

struct Page<'a> {
    options: &'a HtmlExportOptions,
    clean_picture: CleanPicture<'a>,
    out: String,
    redactions: RedactionCounts,
    left_out: BTreeSet<LeftOut>,
    /// The number of each message in the file, for references between branches.
    numbers: HashMap<MessageId, usize>,
    models: BTreeSet<String>,
    cost_usd: Option<f64>,
    images_base64: usize,
    /// How much more [`ParserLoad::work`] this export may do.
    work_left: usize,
    /// Whether a text went into the file as plain text because it could not be formatted.
    has_unformatted_text: bool,
    /// Start of every mark for a formula, up to its number. See [`new_math_mark`].
    math_mark: String,
    colored_bytes: usize,
    /// Loaded for the first code block with a language and freed with the page.
    syntaxes: Option<SyntaxSet>,
}

impl<'a> Page<'a> {
    fn new(options: &'a HtmlExportOptions, clean_picture: CleanPicture<'a>) -> Self {
        Self {
            options,
            clean_picture,
            out: String::new(),
            redactions: RedactionCounts::default(),
            left_out: BTreeSet::new(),
            numbers: HashMap::new(),
            models: BTreeSet::new(),
            cost_usd: None,
            images_base64: 0,
            work_left: MAX_EXPORT_WORK,
            has_unformatted_text: false,
            math_mark: new_math_mark(),
            colored_bytes: 0,
            syntaxes: None,
        }
    }

    fn redact(&mut self, text: &str) -> String {
        if self.options.redact {
            redact_text(text, &mut self.redactions)
        } else {
            text.to_owned()
        }
    }

    /// Writes prose that was already redacted as a whole. The parts of parsed Markdown go
    /// through redaction once more, because an address can be complete only after the parser
    /// has resolved escapes such as `&#64;`.
    fn text(&mut self, text: &str) {
        let text = self.redact(text);
        push_escaped(&mut self.out, &text);
    }

    /// Writes text that is not prose, such as code and names. Characters that reorder the
    /// text around them are shown by their number, so they cannot disguise it.
    fn code(&mut self, text: &str) {
        let text = self.redact(text);
        push_visible(&mut self.out, &text);
    }

    fn message(&mut self, tree: &ConversationTree, message: &Message) {
        let hidden = match message.role {
            Role::System => (!self.options.system_prompt).then_some(LeftOut::SystemPrompt),
            Role::Tool => (!self.options.tool_calls).then_some(LeftOut::ToolCalls),
            Role::User | Role::Assistant => None,
        };
        if let Some(hidden) = hidden {
            self.left_out.insert(hidden);
            return;
        }
        // Older conversations can hold local paths and full addresses of attachments. Such details
        // never go into an export, with or without redaction of the text.
        let message = &*redact_private_details(message);
        let number = self.numbers.len() + 1;
        self.numbers.insert(message.id, number);

        let (class, role) = match message.role {
            Role::System => ("system", "System prompt"),
            Role::User => ("user", "User"),
            Role::Assistant => ("assistant", "Assistant"),
            Role::Tool => ("tool", "Tool result"),
        };
        let _ = write!(
            self.out,
            "<article class=\"message {class}\" id=\"m{number}\">\n<h2>{role}"
        );
        let (index, total, _) = tree.sibling_slice(message.id);
        if total > 1 {
            let _ = write!(self.out, " <small>version {} of {total}</small>", index + 1);
        }
        self.out.push_str("</h2>\n");

        if let Some(reasoning) = message
            .reasoning
            .as_deref()
            .filter(|r| !r.trim().is_empty())
        {
            if self.options.reasoning {
                self.out.push_str(
                    "<details class=\"box\"><summary>Reasoning</summary><div class=\"text\">",
                );
                self.markdown(reasoning);
                self.out.push_str("</div></details>\n");
            } else {
                self.left_out.insert(LeftOut::Reasoning);
            }
        }
        if !message.tool_calls.is_empty() {
            if self.options.tool_calls {
                for call in &message.tool_calls {
                    self.tool_call(call);
                }
            } else {
                self.left_out.insert(LeftOut::ToolCalls);
            }
        }

        if message.role == Role::Tool {
            self.plain(&message.content);
        } else if !message.content.trim().is_empty() {
            self.out.push_str("<div class=\"text\">");
            self.markdown(&message.content);
            self.out.push_str("</div>\n");
        }

        if !message.attachments.is_empty() {
            if self.options.attachments {
                for attachment in &message.attachments {
                    self.attachment(attachment);
                }
            } else {
                self.left_out.insert(LeftOut::Attachments);
            }
        }
        self.sources(&message.citations);
        self.message_status(&message.status);
        self.message_footer(message);
        self.out.push_str("</article>\n");
    }

    /// Lists the portable, redacted sources cited by a reply, without private
    /// excerpts or filesystem paths outside the knowledge folder.
    fn sources(&mut self, citations: &[KnowledgeCitation]) {
        let citations = KnowledgeCitation::portable_list(citations);
        if citations.is_empty() {
            return;
        }
        let _ = writeln!(
            self.out,
            "<details class=\"box\"><summary>Sources ({})</summary>\n<ul>",
            citations.len()
        );
        for cite in &citations {
            let _ = write!(self.out, "<li dir=\"auto\">[{}] ", cite.citation_index);
            if let Some(url) = &cite.url {
                let title = self.redact(&cite.relative_path);
                let safe_url = is_safe_url(url)
                    .then(|| self.redact(url))
                    .filter(|redacted| !redacted.contains('‹'));
                match safe_url {
                    Some(href) if title == href => {
                        self.open_link(&href);
                        self.out.push_str("<bdi>");
                        push_visible(&mut self.out, &href);
                        self.out.push_str("</bdi></a>");
                    }
                    Some(href) => {
                        self.out.push_str("<bdi>");
                        push_visible(&mut self.out, &title);
                        self.out.push_str("</bdi> · ");
                        self.open_link(&href);
                        self.out.push_str("<bdi>");
                        push_visible(&mut self.out, &href);
                        self.out.push_str("</bdi></a>");
                    }
                    None => {
                        self.out.push_str("<bdi>");
                        push_visible(&mut self.out, &title);
                        self.out.push_str("</bdi>");
                    }
                }
            } else {
                let base = match (cite.folder_name.is_empty(), cite.relative_path.is_empty()) {
                    (false, false) => {
                        Cow::Owned(format!("{}/{}", cite.folder_name, cite.relative_path))
                    }
                    (true, false) => Cow::Borrowed(cite.relative_path.as_str()),
                    (false, true) => Cow::Borrowed(cite.folder_name.as_str()),
                    (true, true) => Cow::Borrowed("source"),
                };
                let mut location = base.into_owned();
                if cite.start_line > 0 {
                    let _ = write!(location, ":{}", cite.start_line);
                    if cite.end_line > cite.start_line {
                        let _ = write!(location, "-{}", cite.end_line);
                    }
                }
                self.out.push_str("<code>");
                self.code(&location);
                self.out.push_str("</code>");
            }
            self.out.push_str("</li>\n");
        }
        self.out.push_str("</ul>\n</details>\n");
    }

    fn message_status(&mut self, status: &MessageStatus) {
        let note = match status {
            MessageStatus::Complete => return,
            MessageStatus::Pending | MessageStatus::Streaming => {
                "Generation in progress at export time.".to_owned()
            }
            MessageStatus::Cancelled => "This reply was stopped before it was complete.".to_owned(),
            MessageStatus::EndedEarly(reason) => reason.notice().into_owned(),
            MessageStatus::Error(error) => format!("This reply failed: {error}"),
        };
        self.out.push_str("<p class=\"note\" dir=\"auto\">");
        self.code(&note);
        self.out.push_str("</p>\n");
    }

    fn message_footer(&mut self, message: &Message) {
        let _ = write!(
            self.out,
            "<footer>{}",
            message.created_at.format("%Y-%m-%d %H:%M UTC")
        );
        if self.options.model_and_cost {
            let has_model = if let Some(model) = message
                .model_id
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                let model = self.redact(model);
                self.out.push_str(" · ");
                push_visible(&mut self.out, &model);
                self.models.insert(model);
                true
            } else {
                false
            };
            if let Some(primary) = message
                .fallback_from_model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                let primary = self.redact(primary);
                if has_model {
                    self.out.push_str(" (fallback from ");
                    push_visible(&mut self.out, &primary);
                    self.out.push(')');
                } else {
                    self.out.push_str(" · fallback from ");
                    push_visible(&mut self.out, &primary);
                }
            }
            if let Some(usage) = message.usage {
                let _ = write!(
                    self.out,
                    " · {} tokens in, {} out",
                    usage.input_tokens, usage.output_tokens
                );
            }
            if let Some(cost) = message.estimated_cost_usd().filter(|cost| cost.is_finite()) {
                let _ = write!(self.out, " · about {}", shale_core::format::usd(cost));
                *self.cost_usd.get_or_insert(0.0) += cost;
            }
        }
        self.out.push_str("</footer>\n");
    }

    fn branch_heading(&mut self, branch: &[&Message]) {
        self.out
            .push_str("<h2 class=\"branch\">Another branch<small> ");
        let parent = branch
            .first()
            .and_then(|message| message.parent_id)
            .and_then(|parent| self.numbers.get(&parent));
        match parent {
            Some(number) => {
                let _ = write!(
                    self.out,
                    "continues from <a href=\"#m{number}\">message {number}</a>"
                );
            }
            None => self.out.push_str("from the start of the chat"),
        }
        self.out.push_str("</small></h2>\n");
    }

    /// Writes text as it is, without reading it as Markdown.
    fn plain(&mut self, text: &str) {
        self.out.push_str("<pre class=\"wrap\" dir=\"auto\">");
        self.code(text);
        self.out.push_str("</pre>\n");
    }

    fn tool_call(&mut self, call: &ToolCallRecord) {
        self.out
            .push_str("<details class=\"box\"><summary>Tool call: <bdi>");
        self.code(&call.tool_name);
        self.out.push_str("</bdi> <small>on <bdi>");
        self.code(&call.server_id);
        self.out
            .push_str("</bdi></small></summary>\n<p>Arguments</p>\n");
        let arguments = self.redact_json(&call.arguments);
        self.plain(&serde_json::to_string_pretty(&arguments).unwrap_or_default());

        match &call.approval {
            ToolApprovalState::Denied { reason } => {
                self.out.push_str("<p>Not run:</p>\n");
                self.plain(reason);
            }
            ToolApprovalState::Cancelled { reason } => {
                self.out.push_str("<p>Stopped:</p>\n");
                self.plain(reason);
            }
            ToolApprovalState::Pending | ToolApprovalState::Approved => {}
        }
        if let Some(output) = &call.output {
            self.out.push_str(if output.is_error {
                "<p>Error</p>\n"
            } else {
                "<p>Result</p>\n"
            });
            match &output.structured_content {
                Some(structured) if output.content.trim().is_empty() => {
                    let structured = self.redact_json(structured);
                    self.plain(&serde_json::to_string_pretty(&structured).unwrap_or_default());
                }
                _ => self.plain(&output.content),
            }
        }
        self.out.push_str("</details>\n");
    }

    /// Redacts each text in `value` before it is written as JSON, where escapes would hide
    /// the start of a path or key.
    fn redact_json(&mut self, value: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::String(text) => Value::String(self.redact(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.redact_json(item)).collect())
            }
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(name, field)| (self.redact(name), self.redact_json(field)))
                    .collect(),
            ),
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        }
    }

    fn attachment(&mut self, attachment: &Attachment) {
        let name = self.redact(&attachment.name);
        let data = attachment.data_base64.as_deref().map(str::trim);

        if attachment.kind == AttachmentKind::Image {
            match self.picture(data) {
                Ok((mime_type, data)) => {
                    self.images_base64 += data.len();
                    let _ = write!(
                        self.out,
                        "<figure><img src=\"data:{mime_type};base64,{data}\""
                    );
                    push_attribute(&mut self.out, "alt", &name);
                    self.out.push_str("><figcaption dir=\"auto\">");
                    push_visible(&mut self.out, &name);
                    self.out.push_str("</figcaption></figure>\n");
                }
                Err(problem) => self.attachment_line("Picture", &name, &problem),
            }
            return;
        }

        if attachment.is_pdf() {
            self.attachment_line("PDF document", &name, "binary PDF not embedded");
            return;
        }

        let Some(text) = data.and_then(decode_base64_utf8) else {
            self.attachment_line("Attachment", &name, "only the name is included");
            return;
        };
        let text = self.redact(&text);
        let shown = &text[..text.floor_char_boundary(MAX_ATTACHMENT_TEXT)];
        self.out
            .push_str("<details class=\"box\"><summary>Attachment: <bdi>");
        push_visible(&mut self.out, &name);
        self.out.push_str("</bdi></summary>\n");
        self.plain(shown);
        if shown.len() < text.len() {
            self.out
                .push_str("<p class=\"note\">The rest of this text was too long to include.</p>\n");
        }
        self.out.push_str("</details>\n");
    }

    /// Returns the type and the cleaned data of a picture, or why it is not in the file.
    fn picture<'d>(&self, data: Option<&'d str>) -> Result<(&'static str, Cow<'d, str>), String> {
        let fits = |data: &str| {
            data.len() <= MAX_IMAGE_BASE64 && self.images_base64 + data.len() <= MAX_IMAGES_BASE64
        };
        let data = data
            .filter(|data| image_type(data).is_some())
            .ok_or("not available")?;
        if !fits(data) {
            return Err("too large to include".to_owned());
        }
        let cleaned =
            (self.clean_picture)(data).map_err(|reason| format!("not included: {reason}"))?;
        let data = cleaned.map_or(Cow::Borrowed(data), Cow::Owned);
        // Cleaning can turn the pixels, which can change the format and the size.
        let mime_type = image_type(&data).ok_or("not available")?;
        if !fits(&data) {
            return Err("too large to include".to_owned());
        }
        Ok((mime_type, data))
    }

    fn attachment_line(&mut self, kind: &str, name: &str, note: &str) {
        let _ = write!(self.out, "<p class=\"note\">{kind}: <bdi>");
        push_visible(&mut self.out, name);
        self.out.push_str("</bdi> (");
        push_escaped(&mut self.out, note);
        self.out.push_str(")</p>\n");
    }

    fn markdown(&mut self, source: &str) {
        let source = self.redact(source);
        if !self.formatted(&source) {
            self.has_unformatted_text = true;
            self.plain(&source);
        }
    }

    /// Writes `source` as formatted text. Returns `false`, and writes nothing, if that would
    /// take too long, become too large, or if the parser cannot read the text.
    fn formatted(&mut self, source: &str) -> bool {
        if source.len() > MAX_MARKDOWN_BYTES || math_search_work(source) > MAX_MESSAGE_WORK {
            return false;
        }
        while source.contains(&self.math_mark) {
            self.math_mark = new_math_mark();
        }
        let mark = self.math_mark.clone();
        let (prepared, math) = take_out_math(source, &mark);
        // The check and the parser must get exactly the same text, in which formulas have become
        // marks.
        let prepared = text_for_parser(&prepared);
        let load = parser_load(prepared);
        if load.containers > MAX_CONTAINERS || load.work > MAX_MESSAGE_WORK.min(self.work_left) {
            return false;
        }
        self.work_left -= load.work;
        // Version 1.0.0 of the parser panics on some texts (wooorm/markdown-rs#275).
        let parsed =
            catch_expected_panic(|| markdown::to_mdast(prepared, &markdown::ParseOptions::gfm()));
        let Some(Ok(root)) = parsed else {
            tracing::warn!("the Markdown parser failed, so a message is exported as plain text");
            return false;
        };

        let start = self.out.len();
        let redactions = self.redactions;
        let limit = start + MIN_OUTPUT_LIMIT + MAX_OUTPUT_GROWTH * source.len();
        let mut addresses = HashMap::new();
        collect_definitions(&root, &mut addresses, 0);
        let mut writer = MarkdownWriter {
            page: self,
            source: prepared,
            mark: &mark,
            math: &math,
            definitions: HashMap::new(),
            limit,
            in_link: false,
        };
        // Many links can share one long address, so each address is checked only once.
        writer.definitions = addresses
            .into_iter()
            .map(|(name, url)| (name, writer.safe_url(url)))
            .collect();
        writer.node(&root, 0);
        if writer.is_full() {
            self.out.truncate(start);
            self.redactions = redactions;
            return false;
        }
        true
    }

    fn finish(
        self,
        title: &str,
        conversation: &shale_core::Conversation,
        other_branches: usize,
    ) -> HtmlExport {
        let mut html = String::with_capacity(self.out.len() + 8 * 1024);
        let _ = write!(
            html,
            "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n\
             <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; \
             img-src data:; style-src 'sha256-{}'; base-uri 'none'; form-action 'none'\">\n\
             <meta name=\"referrer\" content=\"no-referrer\">\n\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
             <meta name=\"color-scheme\" content=\"light dark\">\n<title>",
            STYLE.hash
        );
        push_visible(&mut html, title);
        let _ = write!(
            html,
            "</title>\n<style>{}</style>\n</head>\n<body>\n<main>\n<header>\n<h1 dir=\"auto\">",
            STYLE.css
        );
        push_visible(&mut html, title);
        let messages = self.numbers.len();
        let _ = write!(
            html,
            "</h1>\n<p>{messages} {} · started {}",
            if messages == 1 { "message" } else { "messages" },
            conversation.created_at.format("%Y-%m-%d %H:%M UTC")
        );
        if !self.models.is_empty() {
            html.push_str(" · ");
            for (index, model) in self.models.iter().enumerate() {
                if index > 0 {
                    html.push_str(", ");
                }
                push_visible(&mut html, model);
            }
        }
        if let Some(cost) = self.cost_usd {
            let _ = write!(html, " · about {} in total", shale_core::format::usd(cost));
        }
        html.push_str("</p>\n");

        let mut left_out: Vec<String> = self
            .left_out
            .iter()
            .map(|part| part.label().to_owned())
            .collect();
        if other_branches > 0 && !self.options.all_branches {
            left_out.push(if other_branches == 1 {
                "1 other branch".to_owned()
            } else {
                format!("{other_branches} other branches")
            });
        }
        if !left_out.is_empty() {
            let _ = writeln!(html, "<p>Not included: {}.</p>", left_out.join(", "));
        }
        if self.has_unformatted_text {
            html.push_str(
                "<p>Some text could not be formatted, so it is shown as plain text.</p>\n",
            );
        }
        if self.options.redact {
            let _ = writeln!(
                html,
                "<p>Shale looked for private details in known forms and replaced: {}. Others \
                 can still be in this file.</p>",
                self.redactions.summary()
            );
        }
        html.push_str("</header>\n");
        html.push_str(&self.out);
        html.push_str("</main>\n</body>\n</html>\n");
        HtmlExport {
            html,
            redactions: self.redactions,
        }
    }

    /// Writes `code` with the colors of `language`, or without colors if the language is not
    /// known or the text is too long to color quickly.
    fn colored_code(&mut self, language: Option<&str>, code: &str) {
        let is_short = code.len() <= MAX_COLORED_BLOCK
            && self.colored_bytes + code.len() <= MAX_COLORED_TOTAL
            && code.lines().all(|line| line.len() <= MAX_COLORED_LINE);
        let Some(language) = language.filter(|_| is_short) else {
            self.code(code);
            return;
        };
        let code = self.redact(code);
        let syntaxes = self
            .syntaxes
            .get_or_insert_with(two_face::syntax::extra_newlines);
        match syntaxes
            .find_syntax_by_token(language)
            .filter(|syntax| syntax.name != "Plain Text")
        {
            Some(syntax) => {
                self.colored_bytes += code.len();
                push_colored(&mut self.out, syntaxes, syntax, &code);
            }
            None => push_visible(&mut self.out, &code),
        }
    }
}

/// Writes one parsed Markdown document.
struct MarkdownWriter<'p, 'a, 'm> {
    page: &'p mut Page<'a>,
    /// The text that was parsed, to which the positions of the nodes refer.
    source: &'m str,
    /// Start of the marks in `source`, and the formulas that they stand for.
    mark: &'m str,
    math: &'m [Math],
    /// The addresses of reference links by name, or `None` for those that must not open.
    definitions: HashMap<&'m str, Option<String>>,
    /// Length of the page at which writing stops, see [`MAX_OUTPUT_GROWTH`].
    limit: usize,
    /// HTML does not allow a link inside another one, but a picture can be inside a link.
    in_link: bool,
}

impl MarkdownWriter<'_, '_, '_> {
    fn is_full(&self) -> bool {
        self.page.out.len() > self.limit
    }

    fn nodes(&mut self, nodes: &[Node], depth: usize) {
        for node in nodes {
            self.node(node, depth);
        }
    }

    fn wrapped(&mut self, open: &str, nodes: &[Node], close: &str, depth: usize) {
        self.page.out.push_str(open);
        self.nodes(nodes, depth + 1);
        self.page.out.push_str(close);
    }

    fn node(&mut self, node: &Node, depth: usize) {
        if self.is_full() {
            return;
        }
        if depth > MAX_MARKDOWN_DEPTH {
            let text = node
                .position()
                .and_then(|at| self.source.get(at.start.offset..at.end.offset))
                .unwrap_or_default();
            let text = self.restore_math(text);
            self.page.text(&text);
            return;
        }
        match node {
            Node::Root(root) => self.nodes(&root.children, depth + 1),
            Node::Paragraph(paragraph) => {
                self.wrapped("<p dir=\"auto\">", &paragraph.children, "</p>\n", depth);
            }
            Node::Heading(heading) => {
                // The file uses the first two levels for its title and the messages.
                let level = (heading.depth + 2).min(6);
                let open = format!("<h{level} dir=\"auto\">");
                self.wrapped(&open, &heading.children, &format!("</h{level}>\n"), depth);
            }
            Node::Blockquote(quote) => {
                self.wrapped("<blockquote>\n", &quote.children, "</blockquote>\n", depth);
            }
            Node::List(list) if list.ordered => {
                let open = format!("<ol start=\"{}\">\n", list.start.unwrap_or(1));
                self.wrapped(&open, &list.children, "</ol>\n", depth);
            }
            Node::List(list) => self.wrapped("<ul>\n", &list.children, "</ul>\n", depth),
            Node::ListItem(item) => {
                self.page.out.push_str(match item.checked {
                    Some(true) => "<li class=\"task\" dir=\"auto\">☑ ",
                    Some(false) => "<li class=\"task\" dir=\"auto\">☐ ",
                    None => "<li dir=\"auto\">",
                });
                for child in &item.children {
                    match child {
                        // Items of a compact list are not paragraphs.
                        Node::Paragraph(paragraph) if !item.spread => {
                            self.nodes(&paragraph.children, depth + 1);
                        }
                        _ => self.node(child, depth + 1),
                    }
                }
                self.page.out.push_str("</li>\n");
            }
            Node::Table(table) => {
                self.page.out.push_str("<div class=\"scroll\"><table>\n");
                for (index, row) in table.children.iter().enumerate() {
                    if let Node::TableRow(row) = row {
                        self.table_row(&row.children, &table.align, index == 0, depth + 1);
                    }
                }
                self.page.out.push_str("</table></div>\n");
            }
            Node::Code(code) => self.code_block(code.lang.as_deref(), &code.value),
            Node::ThematicBreak(_) => self.page.out.push_str("<hr>\n"),
            Node::FootnoteDefinition(note) => {
                let name = self.restore_math(&note.identifier);
                self.page.out.push_str("<div class=\"footnote\"><sup>");
                self.page.code(&name);
                self.wrapped("</sup> ", &note.children, "</div>\n", depth);
            }
            Node::FootnoteReference(note) => {
                let name = self.restore_math(&note.identifier);
                self.page.out.push_str("<sup>");
                self.page.code(&name);
                self.page.out.push_str("</sup>");
            }
            // Links use reference definitions, which show nothing themselves.
            Node::Definition(_) => {}

            Node::Text(text) => self.text_with_math(&text.value),
            Node::Strong(strong) => {
                self.wrapped("<strong>", &strong.children, "</strong>", depth);
            }
            Node::Emphasis(emphasis) => {
                self.wrapped("<em>", &emphasis.children, "</em>", depth);
            }
            Node::Delete(delete) => self.wrapped("<del>", &delete.children, "</del>", depth),
            Node::InlineCode(code) => {
                let value = self.restore_math(&code.value);
                self.page.out.push_str("<code>");
                self.page.code(&value);
                self.page.out.push_str("</code>");
            }
            Node::Break(_) => self.page.out.push_str("<br>\n"),
            Node::Html(html) => {
                let value = self.restore_math(&html.value);
                let tag = value.trim();
                // Models use this tag for line breaks inside table cells.
                if ["<br>", "<br/>", "<br />"]
                    .iter()
                    .any(|line_break| tag.eq_ignore_ascii_case(line_break))
                {
                    self.page.out.push_str("<br>\n");
                } else {
                    self.page.out.push_str("<code class=\"html\">");
                    self.page.code(&value);
                    self.page.out.push_str("</code>");
                }
            }
            Node::Link(link) => {
                let url = self.safe_url(&link.url);
                self.web_link(url.as_deref(), &link.children, depth);
            }
            Node::LinkReference(link) => {
                let url = self.definitions.get(link.identifier.as_str());
                let url = url.cloned().flatten();
                self.web_link(url.as_deref(), &link.children, depth);
            }
            Node::Image(image) => {
                let url = self.safe_url(&image.url);
                self.remote_image(&image.alt, url.as_deref());
            }
            Node::ImageReference(image) => {
                // Inside a link, the address is not written, so it is not copied either.
                let url = self.definitions.get(image.identifier.as_str());
                let url = url.filter(|_| !self.in_link).cloned().flatten();
                self.remote_image(&image.alt, url.as_deref());
            }

            // The parser creates these only for syntax that is off, or inside a node that is
            // handled above. Their source is still text that the reader should see.
            Node::TableRow(_)
            | Node::TableCell(_)
            | Node::InlineMath(_)
            | Node::Math(_)
            | Node::Toml(_)
            | Node::Yaml(_)
            | Node::MdxjsEsm(_)
            | Node::MdxFlowExpression(_)
            | Node::MdxTextExpression(_)
            | Node::MdxJsxFlowElement(_)
            | Node::MdxJsxTextElement(_) => self.page.text(&node.to_string()),
        }
    }

    fn table_row(&mut self, cells: &[Node], align: &[AlignKind], is_head: bool, depth: usize) {
        let tag = if is_head { "th" } else { "td" };
        self.page.out.push_str("<tr>");
        for (index, cell) in cells.iter().enumerate() {
            let class = match align.get(index) {
                Some(AlignKind::Right) => " class=\"right\"",
                Some(AlignKind::Center) => " class=\"center\"",
                Some(AlignKind::Left | AlignKind::None) | None => "",
            };
            let children = cell.children().map_or(&[][..], Vec::as_slice);
            let open = format!("<{tag}{class} dir=\"auto\">");
            self.wrapped(&open, children, &format!("</{tag}>"), depth);
        }
        self.page.out.push_str("</tr>\n");
    }

    fn code_block(&mut self, language: Option<&str>, code: &str) {
        let code = self.restore_math(code);
        // `rust,ignore` and `rust {1,3}` name the language first.
        let language = language
            .and_then(|info| info.split([',', '{', ' ']).next())
            .filter(|language| !language.is_empty());
        if language.is_some_and(|language| language.eq_ignore_ascii_case("mermaid"))
            && let Ok(graph) = parse_and_layout_mermaid(&code)
            && !graph.nodes.is_empty()
        {
            self.page.diagram(&graph);
            self.page
                .out
                .push_str("<details class=\"box\"><summary>Diagram source</summary>\n");
            self.page.plain(&code);
            self.page.out.push_str("</details>\n");
            return;
        }
        self.page.out.push_str("<pre><code>");
        self.page.colored_code(language, &code);
        self.page.out.push_str("</code></pre>\n");
    }

    /// Writes a link to `url`, or only its text if the address must not open.
    fn web_link(&mut self, url: Option<&str>, children: &[Node], depth: usize) {
        match url {
            Some(url) => {
                self.page.open_link(url);
                self.in_link = true;
                self.wrapped("", children, "</a>", depth);
                self.in_link = false;
            }
            None => self.nodes(children, depth + 1),
        }
    }

    /// Writes a picture from the web as a link, because loading it would tell its server who
    /// opened the file and when.
    fn remote_image(&mut self, alt: &str, url: Option<&str>) {
        let alt = self.restore_math(alt);
        let url = url.filter(|_| !self.in_link);
        if let Some(url) = url {
            self.page.open_link(url);
        }
        self.page.out.push_str("[picture");
        if !alt.trim().is_empty() {
            self.page.out.push_str(": ");
            self.page.code(&alt);
        }
        self.page.out.push(']');
        if url.is_some() {
            self.page.out.push_str("</a>");
        }
    }

    /// Returns `url` without private details if it is safe to open.
    fn safe_url(&mut self, url: &str) -> Option<String> {
        let url = self.restore_math(url);
        if !is_safe_url(&url) {
            return None;
        }
        let redacted = self.page.redact(&url);
        // A web address with a removed query still leads somewhere useful. One with any other
        // replacement does not.
        (!redacted.contains('‹')).then_some(redacted)
    }

    /// Writes the text and shows the formulas that [`take_out_math`] removed from it.
    fn text_with_math(&mut self, text: &str) {
        let mut rest = text;
        while let Some((before, math, after)) = next_math(rest, self.mark, self.math) {
            self.page.text(before);
            self.page.out.push_str(if math.display {
                "<span class=\"math display\""
            } else {
                "<span class=\"math\""
            });
            push_attribute(&mut self.page.out, "title", &math.source);
            self.page.out.push('>');
            self.page.code(&render_latex_unicode(&math.source));
            self.page.out.push_str("</span>");
            rest = after;
        }
        self.page.text(rest);
    }

    /// Puts formulas back as they were written, for places that show no formulas.
    fn restore_math(&self, text: &str) -> String {
        let mut restored = String::with_capacity(text.len());
        let mut rest = text;
        while let Some((before, math, after)) = next_math(rest, self.mark, self.math) {
            restored.push_str(before);
            restored.push_str(&math.original);
            rest = after;
        }
        restored.push_str(rest);
        restored
    }
}

/// A formula that was taken out of a message.
struct Math {
    /// With its delimiters.
    original: String,
    /// Without its delimiters.
    source: String,
    display: bool,
}

/// Returns the start of a mark that no text can know in advance. The mark of the third formula is
/// this, then `2`, then [`MATH_END`].
fn new_math_mark() -> String {
    let (random, _) = uuid::Uuid::new_v4().as_u64_pair();
    format!("{MATH_START}{random:016x}-")
}

/// Replaces the formulas in `source` with marks that start with `mark`. Finds them the way the
/// chat does.
fn take_out_math(source: &str, mark: &str) -> (String, Vec<Math>) {
    let mut math = Vec::new();
    if !["$", "\\[", "\\("]
        .iter()
        .any(|start| source.contains(start))
    {
        return (source.to_owned(), math);
    }
    let mut prepared = String::with_capacity(source.len());
    let mut copied = 0;
    let mut take = |range: std::ops::Range<usize>, latex: String, display: bool| {
        // Only a formula that was already copied as part of an earlier block is skipped.
        if range.start < copied {
            return;
        }
        prepared.push_str(&source[copied..range.start]);
        let _ = write!(prepared, "{mark}{}{MATH_END}", math.len());
        copied = range.end;
        math.push(Math {
            original: source[range].to_owned(),
            source: latex,
            display,
        });
    };
    for block in split_finished_rich_blocks(source) {
        match &block {
            RichBlock::MathDisplay {
                source: latex,
                closed: true,
                ..
            } => {
                // Keep the line break after the formula, which ends the paragraph, and the
                // spaces before it, which can make it part of a list item.
                let start = block.byte_range().start;
                let text = block.as_str(source).trim_end();
                let indent = text.len() - text.trim_start_matches([' ', '\t']).len();
                take(start + indent..start + text.len(), latex.clone(), true);
            }
            RichBlock::Markdown(markdown)
                if !matches!(markdown.kind, MarkdownBlockKind::CodeFence { .. }) =>
            {
                let text = markdown.as_str(source);
                for span in find_math_spans(text) {
                    take(
                        markdown.start + span.start..markdown.start + span.end,
                        math_source_without_quote_markers(text, &span),
                        span.display,
                    );
                }
            }
            _ => {}
        }
    }
    prepared.push_str(&source[copied..]);
    (prepared, math)
}

/// Splits `text` at its first mark.
fn next_math<'t, 'm>(
    text: &'t str,
    mark: &str,
    math: &'m [Math],
) -> Option<(&'t str, &'m Math, &'t str)> {
    let (before, after) = text.split_once(mark)?;
    let (number, rest) = after.split_once(MATH_END)?;
    Some((before, math.get(number.parse::<usize>().ok()?)?, rest))
}

/// The most bytes that the search for formulas may read more than once: from every start of a
/// formula with brackets, it looks for the end.
fn math_search_work(source: &str) -> usize {
    let starts = source.matches("\\[").count() + source.matches("\\(").count();
    starts.saturating_mul(source.len())
}

/// Returns the part of `text` that the Markdown parser reads. The parser skips a byte order mark at
/// the start and then looks for quotes and lists right behind it, so [`parser_load`] must not see
/// the mark either. All marks go, because the parser would skip the next one in turn.
fn text_for_parser(text: &str) -> &str {
    text.trim_start_matches('\u{FEFF}')
}

/// What a text asks of the Markdown parser. All numbers are estimates from above.
#[derive(Debug, Default)]
struct ParserLoad {
    /// Steps that the parser needs, or `usize::MAX` if it could nest emphasis too deeply.
    work: usize,
    /// Most quotes, list items and footnotes within one another.
    containers: usize,
    /// Markers that can start or end emphasis, in the whole text.
    emphasis_markers: usize,
}

/// Estimates what `source` asks of the Markdown parser. This reads `source` once and parses
/// nothing. `source` must come from [`text_for_parser`].
///
/// Three things make version 1.0.0 of the parser slow:
///
/// - It looks for the end of HTML and code, and reads the label of a link again. None of this
///   reaches beyond an empty line, so each counts with the length of its paragraph.
/// - For each piece of a paragraph, such as a run of emphasis markers, it goes through a list of
///   the earlier ones. It also walks through all nested emphasis for each piece of text.
/// - For each piece of the whole message, which is a line, link or table cell, it goes through a
///   list of the earlier ones.
fn parser_load(source: &str) -> ParserLoad {
    #[derive(Default)]
    struct Paragraph {
        length: usize,
        /// Places from which the parser may read the rest of the paragraph.
        searches: usize,
        /// Code ends at the next run of as many backticks, so only the last run of each length
        /// can be searched for in vain.
        backtick_runs: BTreeSet<usize>,
        pieces: usize,
        /// Markers that can start emphasis.
        emphasis_markers: usize,
    }
    impl Paragraph {
        fn work(&self) -> usize {
            if self.emphasis_markers > MAX_EMPHASIS_MARKERS {
                return usize::MAX;
            }
            let searches = self.searches + self.backtick_runs.len();
            (self.length.saturating_mul(searches))
                .saturating_add(self.pieces.saturating_pow(2))
                .saturating_add(3 * self.emphasis_markers.pow(2))
        }
    }

    let mut load = ParserLoad::default();
    let mut pieces = 0_usize;
    let mut paragraph = Paragraph::default();
    let mut fences = Fences::default();
    // For the parser, `\n`, `\r\n` and a single `\r` end a line.
    let lines = source
        .split('\n')
        .flat_map(|line| line.strip_suffix('\r').unwrap_or(line).split('\r'));
    for line in lines {
        pieces += 1;
        // Also counted in code, where it is not needed, so that the limit that protects the stack
        // does not depend on where code starts and ends.
        let (containers, text) = containers_at_start(line);
        load.containers = load.containers.max(containers);
        let is_code = fences.is_code(line, text);
        if is_code || line.trim_matches([' ', '\t']).is_empty() {
            load.work = load
                .work
                .saturating_add(std::mem::take(&mut paragraph).work());
            continue;
        }
        pieces += containers;
        paragraph.length += line.len() + 1;

        let bytes = line.as_bytes();
        let mut previous = b' ';
        for (at, &byte) in bytes.iter().enumerate() {
            let next = bytes.get(at + 1).copied().unwrap_or(b' ');
            let starts_run = byte != previous;
            let is_paragraph_piece = match byte {
                b'|' => {
                    pieces += 1;
                    false
                }
                b']' => {
                    pieces += 1;
                    paragraph.searches += 1;
                    true
                }
                b'[' | b'&' | b'\\' | b'!' | b'@' => true,
                b'<' => {
                    let starts_html =
                        next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?');
                    paragraph.searches += usize::from(starts_html);
                    true
                }
                b'`' => {
                    if starts_run {
                        let run = bytes[at..].iter().take_while(|b| **b == b'`').count();
                        paragraph.backtick_runs.insert(run);
                        // After a backslash, the parser takes the run for a shorter one, which
                        // no later run may match.
                        paragraph.searches += usize::from(previous == b'\\');
                    }
                    starts_run
                }
                b'*' | b'_' | b'~' => {
                    // An underscore inside a word never starts emphasis.
                    let is_inside_word = byte == b'_' && previous.is_ascii_alphanumeric();
                    paragraph.emphasis_markers += usize::from(!is_inside_word);
                    load.emphasis_markers += usize::from(!is_inside_word);
                    starts_run
                }
                // Addresses that become links without any markup.
                b':' => next == b'/',
                b'w' | b'W' => bytes[at..]
                    .get(..4)
                    .is_some_and(|start| start.eq_ignore_ascii_case(b"www.")),
                _ => false,
            };
            paragraph.pieces += usize::from(is_paragraph_piece);
            previous = byte;
        }
    }
    load.work = load
        .work
        .saturating_add(paragraph.work())
        .saturating_add(pieces.saturating_pow(2));
    load
}

/// Finds the lines inside fenced code blocks, in which the parser looks for no emphasis or links.
///
/// Text that is taken for code by mistake would get around the limits, so this follows only
/// fences that start in the first column and cannot be part of anything else. After a fence that
/// is not clear, such as one in a list, all later lines count as text.
#[derive(Default)]
struct Fences {
    /// The character and the length of the fence of the block that is open.
    open: Option<(u8, usize)>,
    is_unclear: bool,
    /// Whether the lines since the last empty one could be the start of HTML, a definition or a
    /// table, which can contain a line that looks like a fence.
    is_paragraph_unclear: bool,
}

impl Fences {
    /// Whether `line` is inside a code block or ends one. `text` is the line without the
    /// containers and spaces at its start. Must be called for every line in turn.
    fn is_code(&mut self, line: &str, text: &str) -> bool {
        let run_length = |text: &str, marker| text.bytes().take_while(|b| *b == marker).count();
        if let Some((marker, length)) = self.open {
            let unindented = line.trim_start_matches(' ');
            let run = run_length(unindented, marker);
            let is_end = line.len() - unindented.len() < 4
                && run >= length
                && unindented[run..].trim_matches([' ', '\t']).is_empty();
            if is_end {
                self.open = None;
            }
            return true;
        }
        if line.trim_matches([' ', '\t']).is_empty() {
            self.is_paragraph_unclear = false;
            return false;
        }
        if let Some(marker @ (b'`' | b'~')) = text.bytes().next() {
            let run = run_length(text, marker);
            // With another backtick in the line, this is code within a paragraph.
            if run >= 3 && (marker == b'~' || !text[run..].contains('`')) {
                if self.is_unclear || self.is_paragraph_unclear || text.len() < line.len() {
                    self.is_unclear = true;
                } else {
                    self.open = Some((marker, run));
                    return false;
                }
            }
        }
        // These kinds of HTML go on after an empty line.
        self.is_unclear |= ["<!", "<?", "<pre", "<script", "<style", "<textarea"]
            .iter()
            .any(|start| {
                text.get(..start.len())
                    .is_some_and(|text| text.eq_ignore_ascii_case(start))
            });
        self.is_paragraph_unclear |=
            text.contains(['<', '[', '|']) || text.contains(":-") || text.contains("-:");
        false
    }
}

/// The most quotes, list items and footnotes that can be open after the start of `line`, or 0 if
/// the line starts none, and the text after them. They are either new or continue from earlier lines. Without a marker, a
/// container continues only on a line that is indented by at least two more columns.
fn containers_at_start(line: &str) -> (usize, &str) {
    let (mut rest, mut columns, mut markers) = (line, 0, 0);
    let text = loop {
        let text = rest.trim_start_matches([' ', '\t']);
        let spaces = &rest[..rest.len() - text.len()];
        // A tab is up to four columns wide.
        columns += spaces.len() + 3 * spaces.matches('\t').count();
        let Some(length) = container_marker_length(text) else {
            break text;
        };
        markers += 1;
        rest = &text[length..];
        // One space belongs to the marker.
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    };
    let containers = if markers == 0 {
        0
    } else {
        markers + columns / 2
    };
    (containers, text)
}

/// Returns the length of the marker of a quote, list item or footnote at the start of `text`.
fn container_marker_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let length = match bytes.first()? {
        b'>' => return Some(1),
        b'[' if bytes.get(1) == Some(&b'^') => {
            let mut end = 2;
            loop {
                match bytes.get(end)? {
                    b']' => break,
                    b'[' | b' ' | b'\t' => return None,
                    b'\\' => end += 2,
                    _ => end += 1,
                }
            }
            return (bytes.get(end + 1) == Some(&b':')).then_some(end + 2);
        }
        b'-' | b'+' | b'*' => 1,
        b'0'..=b'9' => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            if !matches!(bytes.get(digits), Some(b'.' | b')')) {
                return None;
            }
            digits + 1
        }
        _ => return None,
    };
    // A list marker counts only if a space or the end of the line follows it.
    matches!(bytes.get(length), None | Some(b' ' | b'\t')).then_some(length)
}

fn collect_definitions<'n>(
    node: &'n Node,
    definitions: &mut HashMap<&'n str, &'n str>,
    depth: usize,
) {
    if let Node::Definition(definition) = node {
        definitions
            .entry(&definition.identifier)
            .or_insert(&definition.url);
    }
    if depth <= MAX_MARKDOWN_DEPTH {
        for child in node.children().into_iter().flatten() {
            collect_definitions(child, definitions, depth + 1);
        }
    }
}

/// Whether a click on `url` can only open a web page or a mail program.
fn is_safe_url(url: &str) -> bool {
    let has_scheme = ["http://", "https://", "mailto:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
            && url.len() > scheme.len()
    });
    has_scheme && !url.contains(|c: char| c.is_control() || c.is_whitespace())
}

/// Returns the type of a picture from its first bytes, or `None` if `base64` is damaged or is
/// not a format that every browser shows. The type that the attachment claims is not used.
fn image_type(base64: &str) -> Option<&'static str> {
    let digits = base64.trim_end_matches('=');
    let is_complete = base64.len().is_multiple_of(4) && base64.len() - digits.len() <= 2;
    let is_base64 = digits
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'));
    if !is_complete || !is_base64 {
        return None;
    }
    // Compares the start as base64: every three bytes are four characters.
    let starts_with = |signature: &[u8]| {
        let whole = encode_base64(signature);
        let whole = whole.trim_end_matches('=');
        // The last character also holds bits of the byte after the signature.
        let certain = signature.len() * 8 / 6;
        digits.len() > whole.len() && digits.as_bytes()[..certain] == whole.as_bytes()[..certain]
    };
    if starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if starts_with(b"GIF8") {
        Some("image/gif")
    } else if starts_with(b"RIFF") && digits.get(11..16) == Some("XRUJQ") {
        // The characters for `WEBP` at byte 8. The first one also holds bits of the file size.
        Some("image/webp")
    } else {
        None
    }
}

/// Writes `text` so that it is only ever text, both between tags and in a quoted attribute.
fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' | '\t' => out.push(ch),
            // A line break in old text files. HTML does not allow other control characters.
            '\r' => {}
            _ if ch.is_control() => out.push('\u{FFFD}'),
            _ => out.push(ch),
        }
    }
}

/// Like [`push_escaped`], but shows characters that change the direction of the text.
fn push_visible(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find(is_direction_control) {
        push_escaped(out, &rest[..at]);
        let control = rest[at..].chars().next().unwrap_or_default();
        let _ = write!(out, "[U+{:04X}]", u32::from(control));
        rest = &rest[at + control.len_utf8()..];
    }
    push_escaped(out, rest);
}

const fn is_direction_control(ch: char) -> bool {
    matches!(ch, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn push_attribute(out: &mut String, name: &str, value: &str) {
    let _ = write!(out, " {name}=\"");
    push_visible(out, value);
    out.push('"');
}

impl Page<'_> {
    fn open_link(&mut self, url: &str) {
        self.out.push_str("<a rel=\"noopener noreferrer\"");
        push_attribute(&mut self.out, "href", url);
        self.out.push('>');
    }

    /// Draws a Mermaid diagram from the layout that the chat uses.
    fn diagram(&mut self, graph: &LayoutGraph) {
        let _ = writeln!(
            self.out,
            "<div class=\"scroll\"><svg role=\"img\" aria-label=\"Diagram\" \
             width=\"{0:.0}\" height=\"{1:.0}\" viewBox=\"0 0 {0:.0} {1:.0}\">",
            graph.width, graph.height
        );
        for group in &graph.groups {
            let _ = write!(
                self.out,
                "<rect class=\"group\" x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"6\"/>",
                group.x, group.y, group.w, group.h
            );
            self.diagram_label(&group.title, group.x + group.w / 2.0, group.y + 14.0);
        }
        for edge in &graph.edges {
            self.diagram_edge(edge);
        }
        for node in &graph.nodes {
            let (x, y, w, h) = (node.x, node.y, node.w, node.h);
            let (center_x, center_y) = (x + w / 2.0, y + h / 2.0);
            if node.shape == NodeShape::Diamond {
                let _ = write!(
                    self.out,
                    "<polygon class=\"node\" points=\"{center_x:.1},{y:.1} {:.1},{center_y:.1} \
                     {center_x:.1},{:.1} {x:.1},{center_y:.1}\"/>",
                    x + w,
                    y + h
                );
            } else {
                let radius = match node.shape {
                    NodeShape::Rectangle | NodeShape::Subroutine => 2.0,
                    NodeShape::Stadium
                    | NodeShape::Circle
                    | NodeShape::DoubleCircle
                    | NodeShape::StateStart
                    | NodeShape::StateEnd => h / 2.0,
                    _ => 8.0,
                };
                let _ = write!(
                    self.out,
                    "<rect class=\"node\" x=\"{x:.1}\" y=\"{y:.1}\" width=\"{w:.1}\" \
                     height=\"{h:.1}\" rx=\"{radius:.1}\"/>"
                );
            }
            if !matches!(
                node.shape,
                NodeShape::StateStart | NodeShape::StateEnd | NodeShape::StateFork
            ) {
                self.diagram_label(&node.label, center_x, center_y);
            }
        }
        self.out.push_str("</svg></div>\n");
    }

    fn diagram_edge(&mut self, edge: &LayoutEdge) {
        use shale_core::mermaid::EdgeStyle;
        let class = match edge.style {
            EdgeStyle::Dashed | EdgeStyle::Return => "edge dashed",
            EdgeStyle::Thick => "edge thick",
            EdgeStyle::Solid | EdgeStyle::Open | EdgeStyle::Async => "edge",
        };
        let _ = write!(self.out, "<polyline class=\"{class}\" points=\"");
        for point in &edge.points {
            let _ = write!(self.out, "{:.1},{:.1} ", point.x, point.y);
        }
        self.out.push_str("\"/>");
        if edge.style != EdgeStyle::Open
            && let [.., from, to] = edge.points.as_slice()
        {
            let (dx, dy) = (to.x - from.x, to.y - from.y);
            let length = dx.hypot(dy).max(0.1);
            let (dx, dy) = (dx / length * 8.0, dy / length * 8.0);
            let _ = write!(
                self.out,
                "<polygon class=\"arrow\" points=\"{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}\"/>",
                to.x,
                to.y,
                to.x - dx - dy / 2.0,
                to.y - dy + dx / 2.0,
                to.x - dx + dy / 2.0,
                to.y - dy - dx / 2.0
            );
        }
        if let Some(label) = edge.label.as_deref()
            && let (Some(first), Some(last)) = (edge.points.first(), edge.points.last())
        {
            self.diagram_label(
                label,
                f32::midpoint(first.x, last.x),
                f32::midpoint(first.y, last.y) - 8.0,
            );
        }
    }

    fn diagram_label(&mut self, label: &str, x: f32, center_y: f32) {
        const LINE_HEIGHT: f32 = 18.0;
        let lines = label.split('\n').count();
        let mut y = center_y - (lines.saturating_sub(1) as f32) * LINE_HEIGHT / 2.0;
        for line in label.split('\n').filter(|line| !line.is_empty()) {
            let _ = write!(self.out, "<text x=\"{x:.1}\" y=\"{y:.1}\">");
            self.code(line);
            self.out.push_str("</text>");
            y += LINE_HEIGHT;
        }
        self.out.push('\n');
    }
}

/// Returns the style class for a TextMate scope such as `keyword.control.rust`.
fn scope_class(scope: &str) -> Option<&'static str> {
    const CLASSES: &[(&str, &str)] = &[
        ("comment", "c"),
        ("string", "s"),
        ("constant.numeric", "n"),
        ("constant", "l"),
        ("keyword.operator", "o"),
        ("keyword", "k"),
        ("storage", "k"),
        ("entity.name.function", "f"),
        ("support.function", "f"),
        ("variable.function", "f"),
        ("entity.name.tag", "k"),
        ("entity.other.attribute-name", "f"),
        ("entity.name", "t"),
        ("support.type", "t"),
        ("support.class", "t"),
    ];
    CLASSES
        .iter()
        .find(|(prefix, _)| {
            scope
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
        .map(|(_, class)| *class)
}

fn push_colored(out: &mut String, syntaxes: &SyntaxSet, syntax: &SyntaxReference, code: &str) {
    let mut state = ParseState::new(syntax);
    let mut scopes = ScopeStack::new();
    let mut classes: HashMap<syntect::parsing::Scope, Option<&'static str>> = HashMap::new();
    let mut open: Option<&'static str> = None;
    let mut push = |out: &mut String, text: &str, scopes: &ScopeStack| {
        if text.is_empty() {
            return;
        }
        // The innermost scope with a color wins.
        let class = scopes.scopes.iter().rev().find_map(|scope| {
            *classes
                .entry(*scope)
                .or_insert_with(|| scope_class(&scope.build_string()))
        });
        if class != open {
            if open.is_some() {
                out.push_str("</span>");
            }
            if let Some(class) = class {
                let _ = write!(out, "<span class=\"{class}\">");
            }
            open = class;
        }
        push_visible(out, text);
    };
    for line in LinesWithEndings::from(code) {
        let mut written = 0;
        // A line that cannot be parsed keeps the color it starts with.
        for (at, operation) in state.parse_line(line, syntaxes).unwrap_or_default() {
            push(out, &line[written..at], &scopes);
            written = at;
            let _ = scopes.apply(&operation);
        }
        push(out, &line[written..], &scopes);
    }
    if open.is_some() {
        out.push_str("</span>");
    }
}

struct Style {
    css: String,
    /// The hash that lets the content security policy accept this style and no other.
    hash: String,
}

/// The reader's system chooses between Shale's light and dark colors. Paper is always light.
static STYLE: LazyLock<Style> = LazyLock::new(|| {
    let css = format!(
        ":root{{{}}}\n@media screen and (prefers-color-scheme:dark){{:root{{{}}}}}\n{STYLE_RULES}",
        color_variables(&ShaleThemeTokens::shale_light()),
        color_variables(&ShaleThemeTokens::shale_dark()),
    );
    let hash = encode_base64(&Sha256::digest(css.as_bytes()));
    Style { css, hash }
});

fn color_variables(theme: &ShaleThemeTokens) -> String {
    let syntax = &theme.syntax;
    let colors: [(&str, RgbaColor); 14] = [
        ("page", theme.background),
        ("surface", theme.surface),
        ("border", theme.border),
        ("text", theme.text),
        ("muted", theme.text_muted),
        ("link", theme.text_accent),
        ("k", syntax.keyword),
        ("s", syntax.string),
        ("c", syntax.comment),
        ("f", syntax.function),
        ("t", syntax.type_name),
        ("n", syntax.number),
        ("o", syntax.operator),
        ("l", syntax.constant),
    ];
    colors
        .iter()
        .fold(String::new(), |mut variables, (name, color)| {
            let _ = write!(variables, "--{name}:{};", color.to_hex());
            variables
        })
}

const STYLE_RULES: &str = "\
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--text);font:16px/1.6 system-ui,sans-serif;overflow-wrap:anywhere}
main{max-width:52rem;margin:0 auto;padding:2rem 1rem}
h1,h2,h3,h4,h5,h6{line-height:1.3;margin:1.2em 0 .5em}
h1{font-size:1.7rem;margin-top:0}
h2{font-size:.95rem;margin-top:0}
h3{font-size:1.3rem}
h4{font-size:1.15rem}
h5,h6{font-size:1rem}
small{font-weight:400}
header p,small,footer,.note,.box>p{color:var(--muted);font-size:.85rem}
header{border-bottom:1px solid var(--border);margin-bottom:1.5rem}
.message{margin:0 0 1.5rem}
.user,.system{background:var(--surface);border:1px solid var(--border);border-radius:8px;padding:.8rem 1rem}
.user .text p{white-space:pre-line}
.branch{border-top:2px solid var(--border);padding-top:1rem}
a{color:var(--link);unicode-bidi:isolate}
pre,code{font-family:ui-monospace,Menlo,Consolas,monospace;font-size:.875rem}
pre{background:var(--surface);border:1px solid var(--border);border-radius:6px;padding:.75rem;overflow-x:auto;overflow-wrap:normal}
.user pre,.system pre{background:var(--page)}
pre.wrap,code.html{white-space:pre-wrap;overflow-wrap:anywhere}
:not(pre)>code{background:var(--surface);border-radius:4px;padding:.1em .3em;unicode-bidi:isolate}
.box{border:1px solid var(--border);border-radius:6px;margin:.5rem 0;padding:.4rem .75rem}
summary{cursor:pointer;color:var(--muted)}
blockquote{border-inline-start:3px solid var(--border);color:var(--muted);margin:1em 0;padding-inline-start:1rem}
.scroll{overflow-x:auto}
table{border-collapse:collapse}
th,td{border:1px solid var(--border);padding:.3rem .6rem;text-align:start;vertical-align:top;min-width:4rem}
.right{text-align:right}
.center{text-align:center}
.task{list-style:none}
.footnote{color:var(--muted);font-size:.85rem}
.footnote p{display:inline}
hr{border:0;border-top:1px solid var(--border)}
figure{margin:.75rem 0}
figcaption{color:var(--muted);font-size:.85rem}
img{max-width:100%;height:auto;border-radius:6px}
.math{font-family:'STIX Two Math','Cambria Math',serif;font-size:1.05em;white-space:pre-wrap}
.display{display:block;margin:.75rem 0;text-align:center}
svg{max-width:none}
svg text{fill:var(--text);font-size:13px;text-anchor:middle;dominant-baseline:central}
.edge+text,.arrow+text{paint-order:stroke;stroke:var(--page);stroke-width:5px}
.group{fill:none;stroke:var(--border)}
.node{fill:var(--surface);stroke:var(--muted)}
.edge{fill:none;stroke:var(--muted)}
.dashed{stroke-dasharray:5 4}
.thick{stroke-width:3}
.arrow{fill:var(--muted)}
.k{color:var(--k)}
.s{color:var(--s)}
.c{color:var(--c)}
.f{color:var(--f)}
.t{color:var(--t)}
.n{color:var(--n)}
.o{color:var(--o)}
.l{color:var(--l)}
@media print{
main{max-width:none;padding:0}
pre{white-space:pre-wrap;overflow-wrap:anywhere}
.scroll{overflow:visible}
svg{max-width:100%;height:auto}
h2{break-after:avoid}
img,tr,svg{break-inside:avoid}
.text a[href]::after{content:' (' attr(href) ')'}
}
@media print{details::details-content{content-visibility:visible;height:auto}}
";

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Everything that the parser skips at the start of a text or line, everything that starts a
    /// container, and some characters that only look like a space.
    const CONTAINERS: &[&str] = &[
        "\u{FEFF}", "\t", " ", "  ", "    ", "\n", "\n\n", "\r", "\r\n", ">", "-", "- ", "+ ",
        "*\t", "1.", "2) ", "[^a]:", "[^\\]]: ", "a", "a", "\0", "\u{A0}", "\u{2028}", "\u{B}",
        "\u{200B}",
    ];
    /// Code and everything that can hide where it starts and ends.
    const CODE: &[&str] = &[
        "\u{FEFF}", "\t", " ", "    ", "\n", "\n", "\n", "\n\n", "\r", "\r\n", "```", "```\n",
        "\n```\n", "````", "~~~", "~~~\n", "`", "*a*", "*a*", "__a__", "~~a~~", "a", "> ", "- ",
        "[^a]: ", "[a]:", "\"", "<!--", "-->", "<?", "?>", "<pre>", "</pre>", "<div>", "<a>",
        "|a|", "|-|", ":-", "-", "\\", "#", "=",
    ];

    fn text_of(parts: &'static [&'static str]) -> impl Strategy<Value = String> {
        prop::collection::vec(prop::sample::select(parts), 0..14).prop_map(|parts| parts.concat())
    }

    /// Returns the depth of the tree, the most containers within one another, and the number of
    /// all emphasis.
    fn measure(node: &Node) -> (usize, usize, usize) {
        let (mut depth, mut containers, mut emphasis) = (0, 0, 0);
        for child in node.children().into_iter().flatten() {
            let inner = measure(child);
            depth = depth.max(inner.0);
            containers = containers.max(inner.1);
            emphasis += inner.2;
        }
        let is_container = matches!(
            node,
            Node::Blockquote(_) | Node::ListItem(_) | Node::FootnoteDefinition(_)
        );
        let is_emphasis = matches!(node, Node::Emphasis(_) | Node::Strong(_) | Node::Delete(_));
        (
            depth + 1,
            containers + usize::from(is_container),
            emphasis + usize::from(is_emphasis),
        )
    }

    /// Checks that the parser builds nothing from `text` that [`parser_load`] did not count.
    fn check_load(text: &str) -> Result<(), TestCaseError> {
        let text = text_for_parser(text);
        let load = parser_load(text);
        let parsed =
            catch_expected_panic(|| markdown::to_mdast(text, &markdown::ParseOptions::gfm()));
        // The parser panics on some texts, which builds no tree.
        if let Some(Ok(root)) = parsed {
            let (depth, containers, emphasis) = measure(&root);
            prop_assert!(containers <= load.containers, "{containers} in {load:?}");
            prop_assert!(
                2 * emphasis <= load.emphasis_markers,
                "{emphasis} in {load:?}"
            );
            // A list and its item are two levels. The rest is the root, a table with its row and
            // cell, a link and its text.
            prop_assert!(
                depth <= 2 * load.containers + load.emphasis_markers / 2 + 6,
                "{depth} levels in {load:?}"
            );
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(20_000))]

        #[test]
        fn the_check_counts_every_container_of_the_parser(text in text_of(CONTAINERS)) {
            check_load(&text)?;
        }

        #[test]
        fn the_check_takes_no_text_for_code(text in text_of(CODE)) {
            check_load(&text)?;
        }
    }

    #[test]
    fn code_blocks_are_told_from_text() {
        let stars = "/*****/\n".repeat(1_000);
        // The fence itself may count.
        let is_counted = |text: &str| parser_load(text).emphasis_markers > 100;
        for code in [
            format!("Look:\n```c\n{stars}\n{stars}```\nDone"),
            format!("- a\n\n~~~~\n{stars}~~~\n{stars}~~~~"),
            format!("```\r\n{stars}   ``` \r\n"),
        ] {
            assert!(!is_counted(&code), "{}", &code[..12]);
        }
        for text in [
            format!("```\n```\n{stars}"),
            format!("```a`\n{stars}"),
            format!("```\n    ```\n```\n{stars}"),
            format!("<!--\n\n```\n-->\n{stars}"),
            format!("<div>\n```\n\n{stars}"),
            format!("[a]:\n```\n{stars}"),
            format!("- ```\n\n```\n```\n{stars}"),
        ] {
            assert!(is_counted(&text), "{}", &text[..12]);
        }
    }
}
