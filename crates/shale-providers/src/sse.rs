//! Byte-safe incremental Server-Sent Events parser and inline `<think>` splitter.
//!
//! The SSE parser buffers raw **bytes** and only UTF-8-decodes complete lines,
//! so multi-byte characters split across network chunks are never corrupted.
//! It accepts `\n`, `\r\n`, and lone `\r` line terminators (including a `\r\n`
//! pair split across two chunks), strips a leading UTF-8 BOM, joins multi-line
//! `data:` fields with `\n`, ignores `:` comment keep-alives, and flushes a
//! final unterminated event at EOF.

use crate::error::ProviderError;

/// Maximum accepted length of a single SSE line (8 MiB).
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum accepted accumulated length of a multi-line SSE `data:` event (8 MiB).
pub const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum accepted length of SSE `event:` or `id:` metadata fields.
const MAX_FIELD_META_BYTES: usize = 4 * 1024;

/// A single dispatched Server-Sent Event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// Value of the `event:` field, if present.
    pub event: Option<String>,
    /// Concatenated `data:` lines joined with `\n`.
    pub data: String,
    /// Last seen `id:` value, if any.
    pub id: Option<String>,
}

/// Incremental, byte-level SSE parser.
#[derive(Debug, Default)]
pub struct SseParser {
    line: Vec<u8>,
    skip_lf: bool,
    first_line_done: bool,
    data: String,
    has_data: bool,
    event: Option<String>,
    last_id: Option<String>,
}

impl SseParser {
    /// Creates an empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a network chunk and returns all events completed by it.
    ///
    /// # Errors
    /// Returns [`ProviderError::Protocol`] if a single line exceeds [`MAX_LINE_BYTES`]
    /// or accumulated multi-line event data exceeds [`MAX_EVENT_BYTES`].
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        let mut out = Vec::new();
        self.push_into(chunk, &mut out)?;
        Ok(out)
    }

    /// Feeds a network chunk, appending completed events to `out`.
    ///
    /// # Errors
    /// Returns [`ProviderError::Protocol`] if a single line exceeds [`MAX_LINE_BYTES`]
    /// or accumulated multi-line event data exceeds [`MAX_EVENT_BYTES`].
    pub fn push_into(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<SseEvent>,
    ) -> Result<(), ProviderError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let mut start = 0;
        if self.skip_lf {
            self.skip_lf = false;
            if chunk[0] == b'\n' {
                start = 1;
            }
        }
        let mut i = start;
        while i < chunk.len() {
            let b = chunk[i];
            if b == b'\n' || b == b'\r' {
                let seg = &chunk[start..i];
                if self.line.len().saturating_add(seg.len()) > MAX_LINE_BYTES {
                    self.reset_buffers();
                    return Err(ProviderError::Protocol(format!(
                        "SSE line exceeds {MAX_LINE_BYTES} bytes"
                    )));
                }
                self.line.extend_from_slice(seg);
                self.process_line(out)?;
                if b == b'\r' {
                    if i + 1 < chunk.len() {
                        if chunk[i + 1] == b'\n' {
                            i += 1;
                        }
                    } else {
                        self.skip_lf = true;
                    }
                }
                start = i + 1;
            }
            i += 1;
        }
        if start < chunk.len() {
            let seg = &chunk[start..];
            if self.line.len().saturating_add(seg.len()) > MAX_LINE_BYTES {
                self.reset_buffers();
                return Err(ProviderError::Protocol(format!(
                    "SSE line exceeds {MAX_LINE_BYTES} bytes"
                )));
            }
            self.line.extend_from_slice(seg);
        }
        Ok(())
    }

    /// Signals end of stream, returning a final event that lacked its blank-line terminator.
    ///
    /// # Errors
    /// Returns [`ProviderError::Protocol`] if an unterminated trailing `data:` line
    /// pushes accumulated event data past [`MAX_EVENT_BYTES`].
    pub fn finish(&mut self) -> Result<Option<SseEvent>, ProviderError> {
        let mut out = Vec::new();
        if !self.line.is_empty() {
            self.process_line(&mut out)?;
        }
        self.dispatch(&mut out);
        Ok(out.pop())
    }

    fn reset_buffers(&mut self) {
        self.line.clear();
        self.data.clear();
        self.has_data = false;
        self.event = None;
    }

    fn process_line(&mut self, out: &mut Vec<SseEvent>) -> Result<(), ProviderError> {
        let bytes = std::mem::take(&mut self.line);
        let decoded = String::from_utf8_lossy(&bytes);
        let mut line: &str = &decoded;
        if !self.first_line_done {
            self.first_line_done = true;
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
        }
        if line.is_empty() {
            self.dispatch(out);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.find(':') {
            Some(idx) => {
                let value = &line[idx + 1..];
                (&line[..idx], value.strip_prefix(' ').unwrap_or(value))
            }
            None => (line, ""),
        };
        match field {
            "data" => {
                let extra = value.len().saturating_add(usize::from(self.has_data));
                if self.data.len().saturating_add(extra) > MAX_EVENT_BYTES {
                    self.reset_buffers();
                    return Err(ProviderError::Protocol(format!(
                        "SSE event data exceeds {MAX_EVENT_BYTES} bytes"
                    )));
                }
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            "event" => {
                if value.len() <= MAX_FIELD_META_BYTES {
                    self.event = Some(value.to_owned());
                }
            }
            "id" if !value.contains('\0') && value.len() <= MAX_FIELD_META_BYTES => {
                self.last_id = Some(value.to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        if self.has_data {
            out.push(SseEvent {
                event: self.event.take(),
                data: std::mem::take(&mut self.data),
                id: self.last_id.clone(),
            });
            self.has_data = false;
        } else {
            self.event = None;
            self.data.clear();
        }
    }
}

/// A routed segment produced by [`ThinkTagSplitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkSegment {
    /// Visible answer text (outside `<think>` tags).
    Text(String),
    /// Reasoning text (inside `<think>…</think>`).
    Reasoning(String),
    /// All text routed so far was reasoning, because a `</think>` without an
    /// opening tag ended it. Sent at most once per response.
    TextWasReasoning,
}

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ThinkState {
    /// Before the first non-whitespace content has been resolved.
    #[default]
    Leading,
    /// No leading `<think>` was seen. Text is routed as answer text, but a lone
    /// `</think>` may still show that it was reasoning.
    Provisional,
    /// A lone `</think>` ended the text, but only white space has followed it.
    /// The tag and that white space are held back: if nothing else comes, the
    /// text before the tag is all the user gets, so it stays the answer.
    AwaitingAnswer,
    /// Inside the leading `<think>…</think>` block.
    Inside,
    /// Past the reasoning, or known to have none.
    Done,
}

/// Streaming state machine that routes text inside a leading inline
/// `<think>…</think>` block (DeepSeek-R1 distills, QwQ, LM Studio/Ollama
/// defaults) to reasoning.
///
/// Only a `<think>` tag appearing as the first non-whitespace text of the
/// response is treated as a reasoning delimiter; any `<think>` appearing later
/// in prose or code blocks (or after `</think>`) is emitted verbatim as text.
/// Tags split across chunks are handled by holding back any partial tag prefix
/// until the next chunk disambiguates it.
///
/// A response may also be `reasoning…</think>answer`, which servers without a
/// reasoning parser stream when the chat template already contains the opening
/// tag. Its reasoning cannot be recognized before the closing tag, so it is
/// routed as text at once and [`ThinkSegment::TextWasReasoning`] corrects that
/// when the answer starts after the tag. This needs no limit on the length of
/// the reasoning: only the current line is kept.
///
/// If the response ends with nothing but white space after the tag, there is no
/// answer to separate from the reasoning. Everything then stays visible text,
/// including the tag, which may itself be what the user asked for.
#[derive(Debug, Default)]
pub struct ThinkTagSplitter {
    state: ThinkState,
    pending: String,
    trim_leading: bool,
    context: CloseTagContext,
}

impl ThinkTagSplitter {
    /// Creates a splitter ready to inspect the start of a response.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` while inside an open `<think>` block.
    #[must_use]
    pub const fn is_inside(&self) -> bool {
        matches!(self.state, ThinkState::Inside)
    }

    /// Feeds a content delta and appends routed segments to `out`.
    pub fn push(&mut self, input: &str, out: &mut Vec<ThinkSegment>) {
        match self.state {
            ThinkState::Done => {
                self.emit(input, out);
                return;
            }
            // Without this, each piece of a long run of line breaks would scan
            // all pieces before it again.
            ThinkState::AwaitingAnswer if input.trim_start().is_empty() => {
                self.pending.push_str(input);
                return;
            }
            _ => {}
        }
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(input);
        let mut rest: &str = &buf;
        loop {
            match self.state {
                ThinkState::Leading => {
                    let trimmed = rest.trim_start();
                    if trimmed.is_empty() {
                        self.pending = rest.to_owned();
                        break;
                    }
                    if let Some(after_open) = trimmed.strip_prefix(OPEN_TAG) {
                        self.state = ThinkState::Inside;
                        self.trim_leading = true;
                        rest = after_open;
                        continue;
                    }
                    if OPEN_TAG.starts_with(trimmed) {
                        self.pending = rest.to_owned();
                        break;
                    }
                    self.state = ThinkState::Provisional;
                }
                ThinkState::Provisional => {
                    self.route_provisional(rest, out);
                    break;
                }
                ThinkState::AwaitingAnswer => {
                    self.move_text_to_reasoning(&rest[CLOSE_TAG.len()..], out);
                    break;
                }
                ThinkState::Inside => {
                    if let Some(pos) = rest.find(CLOSE_TAG) {
                        self.emit(&rest[..pos], out);
                        self.state = ThinkState::Done;
                        self.trim_leading = true;
                        rest = &rest[pos + CLOSE_TAG.len()..];
                        continue;
                    }
                    let hold = partial_suffix_len(rest, CLOSE_TAG);
                    let (emit, keep) = rest.split_at(rest.len() - hold);
                    self.emit(emit, out);
                    self.pending = keep.to_owned();
                    break;
                }
                ThinkState::Done => {
                    self.emit(rest, out);
                    break;
                }
            }
        }
    }

    /// Ends a response that made no tool call, or was cut short: flushes a
    /// held-back tag, complete or not, as literal text of the current mode.
    pub fn finish(&mut self, out: &mut Vec<ThinkSegment>) {
        let pending = std::mem::take(&mut self.pending);
        self.emit(&pending, out);
        self.end_provisional();
    }

    /// Ends a response whose text is followed by a tool call. The call takes the
    /// place of the answer, so text before a lone `</think>` was reasoning.
    pub fn finish_before_tool_call(&mut self, out: &mut Vec<ThinkSegment>) {
        let ends_reasoning = match self.state {
            ThinkState::AwaitingAnswer => true,
            ThinkState::Provisional => {
                self.pending == CLOSE_TAG
                    && self.context.close_tag_role("", true) == CloseTagRole::Delimiter
            }
            _ => false,
        };
        if ends_reasoning {
            self.pending.clear();
            self.move_text_to_reasoning("", out);
        } else {
            self.finish(out);
        }
    }

    /// Corrects the routing of all text so far, and routes `answer` as text.
    fn move_text_to_reasoning(&mut self, answer: &str, out: &mut Vec<ThinkSegment>) {
        self.end_provisional();
        out.push(ThinkSegment::TextWasReasoning);
        self.trim_leading = true;
        self.emit(answer, out);
    }

    /// Routes `rest` as text until the first think tag decides whether the text
    /// so far was reasoning. Holds back only a partial tag, or a `</think>`
    /// whose role depends on what follows.
    fn route_provisional(&mut self, rest: &str, out: &mut Vec<ThinkSegment>) {
        let close = rest.find(CLOSE_TAG);
        // An opening tag this late is a literal mention, so its closing tag is too.
        if rest
            .find(OPEN_TAG)
            .is_some_and(|open| close.is_none_or(|close| open < close))
        {
            self.end_provisional();
            self.emit(rest, out);
            return;
        }
        let Some(close) = close else {
            let held = partial_suffix_len(rest, CLOSE_TAG).max(partial_suffix_len(rest, OPEN_TAG));
            let (text, partial_tag) = rest.split_at(rest.len() - held);
            self.context.push(text);
            self.emit(text, out);
            self.pending = partial_tag.to_owned();
            return;
        };

        let (text, tag_and_after) = rest.split_at(close);
        self.context.push(text);
        self.emit(text, out);
        let after = &tag_and_after[CLOSE_TAG.len()..];
        match self.context.close_tag_role(after, false) {
            CloseTagRole::Undecided => self.pending = tag_and_after.to_owned(),
            CloseTagRole::Literal => {
                self.end_provisional();
                self.emit(tag_and_after, out);
            }
            CloseTagRole::Delimiter if after.trim_start().is_empty() => {
                self.state = ThinkState::AwaitingAnswer;
                self.pending = tag_and_after.to_owned();
            }
            CloseTagRole::Delimiter => self.move_text_to_reasoning(after, out),
        }
    }

    fn end_provisional(&mut self) {
        self.state = ThinkState::Done;
        self.context = CloseTagContext::default();
    }

    fn emit(&mut self, text: &str, out: &mut Vec<ThinkSegment>) {
        let mut text = text;
        if self.trim_leading {
            text = text.trim_start_matches(['\n', '\r']);
            if text.is_empty() {
                return;
            }
            self.trim_leading = false;
        }
        if text.is_empty() {
            return;
        }
        match (out.last_mut(), self.is_inside()) {
            (Some(ThinkSegment::Reasoning(prev)), true)
            | (Some(ThinkSegment::Text(prev)), false) => {
                prev.push_str(text);
            }
            (_, true) => out.push(ThinkSegment::Reasoning(text.to_owned())),
            (_, false) => out.push(ThinkSegment::Text(text.to_owned())),
        }
    }
}

/// What a `</think>` without a leading `<think>` means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseTagRole {
    /// It ends reasoning whose opening tag was in the chat template.
    Delimiter,
    /// The answer mentions the tag.
    Literal,
    /// The next character is needed to tell.
    Undecided,
}

/// What must be known about the text before the first `</think>` to classify it.
///
/// Only the current line is stored. Everything above it is reduced to the
/// Markdown blocks and spans that are still open, so long reasoning costs
/// neither memory nor repeated scans.
#[derive(Debug, Clone, Default)]
struct CloseTagContext {
    /// Text since the last line break.
    line: String,
    /// Whether any line above has visible text.
    has_text_above: bool,
    /// Code fences left open by the lines above, in both readings of
    /// [`FenceScanner::scan_line`].
    strict_fence: FenceScanner,
    lenient_fence: FenceScanner,
    /// Spans left open by the lines above in the same paragraph.
    span: SpanScanner,
}

impl CloseTagContext {
    fn push(&mut self, text: &str) {
        for piece in text.split_inclusive('\n') {
            self.line.push_str(piece);
            if piece.ends_with('\n') {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        let mut line = std::mem::take(&mut self.line);
        self.has_text_above |= !line.trim().is_empty();
        self.scan_fences(&line);

        let block = BlockLine::parse(&line);
        if block.content.trim().is_empty() || fence_marker(block.content).is_some() {
            // The paragraph ended.
            self.span = SpanScanner::default();
        } else {
            self.scan_span(&line);
        }
        // Keep the allocation for the next line.
        line.clear();
        self.line = line;
    }

    fn scan_fences(&mut self, line: &str) {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        self.strict_fence.scan_line(line, true);
        self.lenient_fence.scan_line(line, false);
    }

    fn scan_span(&mut self, line: &str) {
        if BlockLine::parse(line).is_list_item {
            // A list item starts its own paragraph.
            self.span = SpanScanner::default();
        }
        self.span.scan(line);
    }

    /// Whether a tag at the end of the current line is inside a code fence, a
    /// code span or a quotation.
    fn is_inside_code_or_quotation(&self) -> bool {
        let mut at_tag = self.clone();
        at_tag.scan_span(&self.line);
        // The tag belongs to its line: "~~~</think>" does not close a fence.
        at_tag.scan_fences(&format!("{}{CLOSE_TAG}", self.line));
        at_tag.strict_fence.is_open() || at_tag.lenient_fence.is_open() || at_tag.span.is_open()
    }

    /// Classifies the first `</think>` of a response from the text around it.
    ///
    /// One rule decides. The tag ends reasoning only if both of these hold:
    ///
    /// 1. It stands at the very start of a line, or directly after the last
    ///    character of a line of plain text (not code, a block quote, or an open
    ///    quotation).
    /// 2. A line break, a tool call, or the start of the answer follows directly:
    ///    a letter, a digit, a `#` heading or a code fence. After text that does
    ///    not end a sentence, only a line break counts.
    ///
    /// `at_end` tells that no more text follows, only a tool call. The caller
    /// handles a response that ends at the tag without one.
    ///
    /// Anything else stays visible as text, because showing reasoning is a
    /// smaller fault than hiding part of an answer.
    fn close_tag_role(&self, after: &str, at_end: bool) -> CloseTagRole {
        let line = self.line.as_str();
        let after_text = !line.is_empty();
        if after_text {
            let block = BlockLine::parse(line);
            if block.is_indented_code
                || block.quote_depth > 0
                || line.ends_with(char::is_whitespace)
            {
                return CloseTagRole::Literal;
            }
        }
        if self.is_inside_code_or_quotation() {
            return CloseTagRole::Literal;
        }

        let no_reasoning = !self.has_text_above && line.trim().is_empty();
        let sentence_ended = line.ends_with(['.', '!', '?', '…', '。', '！', '？']);
        match after.chars().next() {
            Some('\n' | '\r') => CloseTagRole::Delimiter,
            None if !at_end => CloseTagRole::Undecided,
            // "</think>" alone has nothing to hide, and "</think>is" is prose.
            _ if no_reasoning => CloseTagRole::Literal,
            _ if after_text && !sentence_ended => CloseTagRole::Literal,
            None | Some('#') => CloseTagRole::Delimiter,
            Some(next) if next.is_alphanumeric() => CloseTagRole::Delimiter,
            Some('`' | '~') if fence_marker(after).is_some() => CloseTagRole::Delimiter,
            // One or two markers may be the start of a fence.
            Some(marker @ ('`' | '~'))
                if !at_end && after.trim_start_matches(marker).is_empty() =>
            {
                CloseTagRole::Undecided
            }
            Some(_) => CloseTagRole::Literal,
        }
    }
}

/// A Markdown line without its block quote and list markers.
#[derive(Debug, Clone, Copy)]
struct BlockLine<'a> {
    /// The line after all markers and indentation.
    content: &'a str,
    /// Bytes before `content`.
    indent: usize,
    quote_depth: usize,
    is_list_item: bool,
    /// Indented far enough, somewhere among the markers, to be a code block.
    is_indented_code: bool,
}

impl<'a> BlockLine<'a> {
    fn parse(line: &'a str) -> Self {
        let mut block = Self {
            content: line,
            indent: 0,
            quote_depth: 0,
            is_list_item: false,
            is_indented_code: false,
        };
        loop {
            let content = block.content.trim_start_matches([' ', '\t']);
            let gap = &block.content[..block.content.len() - content.len()];
            block.is_indented_code |= gap.len() >= 4 || gap.contains('\t');
            let rest = if let Some(rest) = content.strip_prefix('>') {
                block.quote_depth += 1;
                rest
            } else if let Some(rest) = strip_list_marker(content) {
                block.is_list_item = true;
                rest
            } else {
                block.content = content;
                block.indent = line.len() - content.len();
                return block;
            };
            // One space belongs to the marker itself.
            block.content = rest.strip_prefix(' ').unwrap_or(rest);
        }
    }
}

/// Removes a leading `-`, `*`, `+`, `1.` or `1)` that starts a list item.
fn strip_list_marker(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(['-', '*', '+']).or_else(|| {
        let after_digits = text.trim_start_matches(|c: char| c.is_ascii_digit());
        (after_digits.len() < text.len())
            .then(|| after_digits.strip_prefix(['.', ')']))
            .flatten()
    })?;
    (rest.is_empty() || rest.starts_with([' ', '\t'])).then_some(rest)
}

/// Length and character of the code fence marker that starts `content`.
fn fence_marker(content: &str) -> Option<(char, usize)> {
    let marker = content.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = content.len() - content.trim_start_matches(marker).len();
    (len >= 3).then_some((marker, len))
}

/// Like [`fence_marker`], for a line that can open a fence.
fn opening_fence(content: &str) -> Option<(char, usize)> {
    // A backtick in the info string means an inline span such as ```x```.
    fence_marker(content).filter(|&(marker, len)| marker == '~' || !content[len..].contains('`'))
}

/// Whether a fence with this info string may hold a Markdown document, which can
/// contain fences itself.
fn may_hold_markdown(info: &str) -> bool {
    let language = info.split_whitespace().next().unwrap_or_default();
    ["", "markdown", "md", "mdx", "text", "txt", "plaintext"]
        .iter()
        .any(|name| language.eq_ignore_ascii_case(name))
}

/// An open Markdown code fence.
#[derive(Debug, Clone, Copy)]
struct OpenFence {
    marker: char,
    len: usize,
    /// Bytes before the marker on the opening line.
    indent: usize,
    quote_depth: usize,
    may_hold_markdown: bool,
    /// Fences opened inside this one and not closed yet.
    nested: usize,
}

/// Follows code fences from line to line.
#[derive(Debug, Clone, Copy, Default)]
struct FenceScanner {
    open: Option<OpenFence>,
}

impl FenceScanner {
    fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Reads the next line, without its line break.
    ///
    /// In Markdown, a fence also ends with the list item or block quote that
    /// holds it (`ends_with_container`). Models often forget to indent or quote
    /// the code, so callers check both readings.
    ///
    /// In Markdown, fences of equal length do not nest either. Models still write
    /// documents that way, so in a fence that may hold one, a marker with a
    /// language opens an inner fence, and the next bare marker closes only that.
    /// A bare inner opener looks like the end of the outer fence and stays so.
    fn scan_line(&mut self, line: &str, ends_with_container: bool) {
        if let Some(fence) = self.open.as_mut() {
            // Only the quote markers of the opener are not part of the code.
            let mut code = line.trim_start();
            let mut quote_depth = 0;
            while quote_depth < fence.quote_depth
                && let Some(rest) = code.strip_prefix('>')
            {
                code = rest.trim_start();
                quote_depth += 1;
            }
            let left_container = quote_depth < fence.quote_depth
                || (!code.is_empty() && line.len() - code.len() < fence.indent);
            if !(ends_with_container && left_container) {
                let block = BlockLine::parse(code);
                if let Some((marker, len)) = fence_marker(code)
                    && marker == fence.marker
                    && len >= fence.len
                    && code[len..].trim().is_empty()
                {
                    if fence.nested == 0 {
                        self.open = None;
                    } else {
                        fence.nested -= 1;
                    }
                } else if fence.may_hold_markdown
                    // The end of a quoted fence would not be recognized above.
                    && block.quote_depth == 0
                    && let Some((marker, len)) = opening_fence(block.content)
                    && marker == fence.marker
                    && len >= fence.len
                {
                    fence.nested += 1;
                }
                return;
            }
            self.open = None;
        }
        let block = BlockLine::parse(line);
        if let Some((marker, len)) = opening_fence(block.content) {
            self.open = Some(OpenFence {
                marker,
                len,
                indent: block.indent,
                quote_depth: block.quote_depth,
                may_hold_markdown: may_hold_markdown(&block.content[len..]),
                nested: 0,
            });
        }
    }
}

/// Follows inline code spans and quotations through a paragraph.
#[derive(Debug, Clone, Copy, Default)]
struct SpanScanner {
    open_backticks: Option<usize>,
    closing_quote: Option<char>,
}

impl SpanScanner {
    /// Whether the text ends inside a span, or has an unmatched delimiter that
    /// may have opened one.
    fn is_open(&self) -> bool {
        self.open_backticks.is_some() || self.closing_quote.is_some()
    }

    /// Reads the next line of the paragraph, with its line break.
    fn scan(&mut self, line: &str) {
        let mut rest = line;
        while let Some(c) = rest.chars().next() {
            let mut len = c.len_utf8();
            if c == '`' {
                len = rest.len() - rest.trim_start_matches('`').len();
                match self.open_backticks {
                    None => self.open_backticks = Some(len),
                    Some(open) if open == len => self.open_backticks = None,
                    Some(_) => {}
                }
            } else if self.open_backticks.is_none() {
                if c == '\\' {
                    // An escaped character opens nothing.
                    len += rest[len..].chars().next().map_or(0, char::len_utf8);
                } else if self.closing_quote == Some(c) {
                    self.closing_quote = None;
                } else if self.closing_quote.is_none() {
                    self.closing_quote = match c {
                        '"' => Some('"'),
                        '“' => Some('”'),
                        '„' => Some('“'),
                        '«' => Some('»'),
                        '「' => Some('」'),
                        '『' => Some('』'),
                        _ => None,
                    };
                }
            }
            rest = &rest[len..];
        }
    }
}

/// Length of the longest proper suffix of `text` that is a prefix of `tag`.
fn partial_suffix_len(text: &str, tag: &str) -> usize {
    let max = (tag.len() - 1).min(text.len());
    (1..=max)
        .rev()
        .find(|&k| {
            let start = text.len() - k;
            text.is_char_boundary(start) && tag.starts_with(&text[start..])
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use shale_core::move_text_to_reasoning;

    use super::*;

    fn parse_all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(p.push(c).unwrap());
        }
        out.extend(p.finish().unwrap());
        out
    }

    #[test]
    fn finish_propagates_max_event_bytes_error() {
        let mut p = SseParser::new();
        let mut first = Vec::with_capacity(MAX_EVENT_BYTES + 16);
        first.extend_from_slice(b"data: ");
        first.resize(first.len() + MAX_EVENT_BYTES - 10, b'a');
        first.push(b'\n');
        assert!(p.push(&first).unwrap().is_empty());

        // Final unterminated line pushes accumulated data past MAX_EVENT_BYTES at EOF.
        let tail = b"data: 0123456789abcdef";
        assert!(p.push(tail).unwrap().is_empty());
        let err = p.finish().expect_err("EOF overflow must return error");
        assert!(
            matches!(err, ProviderError::Protocol(ref m) if m.contains("SSE event data exceeds")),
            "expected Protocol size-limit error, got {err:?}"
        );
        // Subsequent finish after reset succeeds cleanly with None.
        assert_eq!(p.finish().unwrap(), None);
    }

    #[test]
    fn splits_multibyte_utf8_across_chunks() {
        let full = "data: hi 🦀 é\n\n".as_bytes();
        // Split at every possible byte offset.
        for cut in 1..full.len() {
            let ev = parse_all(&[&full[..cut], &full[cut..]]);
            assert_eq!(ev.len(), 1, "cut={cut}");
            assert_eq!(ev[0].data, "hi 🦀 é");
        }
    }

    #[test]
    fn handles_crlf_cr_lf_bom_comments_and_multiline() {
        let input = "\u{feff}: OPENROUTER PROCESSING\r\n\r\nevent: a\r\ndata: one\r\ndata:two\r\n\r\ndata: three\rdata: four\r\rdata: five\n\n";
        let bytes = input.as_bytes();
        for cut in 1..bytes.len() {
            let ev = parse_all(&[&bytes[..cut], &bytes[cut..]]);
            assert_eq!(ev.len(), 3, "cut={cut}");
            assert_eq!(ev[0].event.as_deref(), Some("a"));
            assert_eq!(ev[0].data, "one\ntwo");
            assert_eq!(ev[1].data, "three\nfour");
            assert_eq!(ev[2].data, "five");
        }
    }

    #[test]
    fn flushes_final_event_without_blank_line() {
        let ev = parse_all(&[b"data: tail"]);
        assert_eq!(
            ev,
            vec![SseEvent {
                event: None,
                data: "tail".into(),
                id: None
            }]
        );
        assert!(parse_all(&[b": only a comment\n"]).is_empty());
    }

    fn split_all(chunks: &[&str]) -> (String, String) {
        let mut s = ThinkTagSplitter::new();
        let mut out = Vec::new();
        for c in chunks {
            s.push(c, &mut out);
        }
        s.finish(&mut out);
        let mut text = String::new();
        let mut reasoning = None;
        for seg in out {
            match seg {
                ThinkSegment::Text(t) => text.push_str(&t),
                ThinkSegment::Reasoning(r) => {
                    reasoning.get_or_insert_with(String::new).push_str(&r);
                }
                ThinkSegment::TextWasReasoning => {
                    move_text_to_reasoning(&mut text, &mut reasoning, 0);
                }
            }
        }
        (text, reasoning.unwrap_or_default())
    }

    #[test]
    fn think_tags_split_at_every_offset() {
        let full = "<think>\nLet me reason 🤔.\n</think>\n\nThe answer is 42 < 43.";
        let idx: Vec<usize> = full.char_indices().map(|(i, _)| i).skip(1).collect();
        for &a in &idx {
            let (text, reasoning) = split_all(&[&full[..a], &full[a..]]);
            assert_eq!(reasoning, "Let me reason 🤔.\n", "cut={a}");
            assert_eq!(text, "The answer is 42 < 43.", "cut={a}");
        }
        let chars: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        let (text, reasoning) = split_all(&refs);
        assert_eq!(reasoning, "Let me reason 🤔.\n");
        assert_eq!(text, "The answer is 42 < 43.");
    }

    #[test]
    fn unterminated_partial_tag_is_literal_text() {
        let (text, reasoning) = split_all(&["a <thi"]);
        assert_eq!(text, "a <thi");
        assert!(reasoning.is_empty());
    }

    #[test]
    fn leading_whitespace_before_think_tag_splits_cleanly() {
        let full = "  \n\t<think>\nLet me reason.\n</think>\n\nFinal answer.";
        let idx: Vec<usize> = full.char_indices().map(|(i, _)| i).skip(1).collect();
        for &cut in &idx {
            let (text, reasoning) = split_all(&[&full[..cut], &full[cut..]]);
            assert_eq!(reasoning, "Let me reason.\n", "cut={cut}");
            assert_eq!(text, "Final answer.", "cut={cut}");
        }
        let chars: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        let (text, reasoning) = split_all(&refs);
        assert_eq!(reasoning, "Let me reason.\n");
        assert_eq!(text, "Final answer.");
    }

    #[test]
    fn leading_whitespace_before_non_think_text_is_preserved() {
        for full in [
            "  \n<p>hello</p>",
            "  \n<this>not think</this>",
            "\t  plain",
        ] {
            let idx: Vec<usize> = full.char_indices().map(|(i, _)| i).skip(1).collect();
            for &cut in &idx {
                let (text, reasoning) = split_all(&[&full[..cut], &full[cut..]]);
                assert_eq!(text, full, "cut={cut}");
                assert!(reasoning.is_empty(), "cut={cut}");
            }
        }
    }

    #[test]
    fn mid_response_think_tag_in_prose_and_code_is_literal_text() {
        let cases = [
            "DeepSeek uses <think>reasoning</think> tags to delimit chain of thought.",
            "Example of an unclosed <think> tag in prose.",
            "```xml\n<think>\nstep 1\n</think>\n```\nDone.",
        ];
        for full in cases {
            let idx: Vec<usize> = full.char_indices().map(|(i, _)| i).skip(1).collect();
            for &cut in &idx {
                let (text, reasoning) = split_all(&[&full[..cut], &full[cut..]]);
                assert_eq!(text, full, "cut={cut}");
                assert!(reasoning.is_empty(), "cut={cut}");
            }
            let chars: Vec<String> = full.chars().map(String::from).collect();
            let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
            let (text, reasoning) = split_all(&refs);
            assert_eq!(text, full);
            assert!(reasoning.is_empty());
        }
    }

    #[test]
    fn think_tag_after_closing_think_block_is_literal_text() {
        let full = "<think>\nPlan.\n</think>\n\nUse <think>example</think> in prose.";
        let idx: Vec<usize> = full.char_indices().map(|(i, _)| i).skip(1).collect();
        for &cut in &idx {
            let (text, reasoning) = split_all(&[&full[..cut], &full[cut..]]);
            assert_eq!(reasoning, "Plan.\n", "cut={cut}");
            assert_eq!(text, "Use <think>example</think> in prose.", "cut={cut}");
        }
        let chars: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        let (text, reasoning) = split_all(&refs);
        assert_eq!(reasoning, "Plan.\n");
        assert_eq!(text, "Use <think>example</think> in prose.");
    }

    /// Splits `full` in one delta, at every offset, and per character, and
    /// requires the same result each time.
    fn split_at_every_offset(full: &str) -> (String, String) {
        let whole = split_all(&[full]);
        for (cut, _) in full.char_indices() {
            assert_eq!(split_all(&[&full[..cut], &full[cut..]]), whole, "cut={cut}");
        }
        let chars: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        assert_eq!(split_all(&refs), whole);
        whole
    }

    #[test]
    fn lone_closing_tag_routes_prefix_to_reasoning() {
        for (full, expected_reasoning, expected_text) in [
            (
                "step 1\nstep 2 🤔\n</think>\n\nFinal answer",
                "step 1\nstep 2 🤔\n",
                "Final answer",
            ),
            ("\nPlan.\r\n</think>\r\n\r\nDone", "Plan.\r\n", "Done"),
            ("reasoning...</think>answer", "reasoning...", "answer"),
            ("Plan\n</think>answer", "Plan\n", "answer"),
            // Without final punctuation, a line break after the tag decides.
            (
                "So it is 42</think>\n\nIt is 42.",
                "So it is 42",
                "It is 42.",
            ),
            ("a\n(b)</think>\r\nc", "a\n(b)", "c"),
            ("**Plan:**</think>\nDone", "**Plan:**", "Done"),
            ("答案是四十二</think>\n\n四十二", "答案是四十二", "四十二"),
            ("Ready 🤔</think>\nDone", "Ready 🤔", "Done"),
            ("</think>\n\nNo reasoning", "", "No reasoning"),
            (
                "Try `x`:\n```rust\nlet x = 1;\n```\nGood.\n</think>\n\nUse `</think>`.",
                "Try `x`:\n```rust\nlet x = 1;\n```\nGood.\n",
                "Use `</think>`.",
            ),
            (
                "1. Add.\n2. It is 42.</think>\n\n42",
                "1. Add.\n2. It is 42.",
                "42",
            ),
            ("- It is 42</think>\n42", "- It is 42", "42"),
            (
                "1. Try:\n   ```sh\n   ls\n   ```\n\nGood.</think>\n\nRun `ls`.",
                "1. Try:\n   ```sh\n   ls\n   ```\n\nGood.",
                "Run `ls`.",
            ),
            (
                "> ```\n> a\n> ```\n\nThe \"a\" and ``b`` fit.\n</think>\n\nYes",
                "> ```\n> a\n> ```\n\nThe \"a\" and ``b`` fit.\n",
                "Yes",
            ),
            // Fences in a Markdown example, all closed.
            (
                "```markdown\n```py\nx\n```\n```\nGood.\n</think>\n\nYes",
                "```markdown\n```py\nx\n```\n```\nGood.\n",
                "Yes",
            ),
            // Code that was started twice is not a nested fence.
            (
                "```py\nx\n```py\ny\n```\nGood.\n</think>\n\nYes",
                "```py\nx\n```py\ny\n```\nGood.\n",
                "Yes",
            ),
            // A complete leading block.
            ("<think>\nPlan.\n</think>\n\nDone", "Plan.\n", "Done"),
        ] {
            let (text, reasoning) = split_at_every_offset(full);
            assert_eq!(reasoning, expected_reasoning, "{full:?}");
            assert_eq!(text, expected_text, "{full:?}");
        }
    }

    #[test]
    fn answers_mentioning_the_closing_tag_stay_text() {
        for full in [
            "Close the block with `</think>` and continue.",
            "Close the block with </think> and continue.",
            "The tag \"</think>\" ends it.",
            "Example:\n```xml\nstep 1\n</think>\n```\nDone.",
            "Example:\n~~~\nstep 1.</think>\n~~~\nDone.",
            "1. Example:\n   ````md\n   ```\n   </think>\n   ````",
            "Example:\n\n    </think>\n\nDone.",
            "Stop at\n</think> when parsing.",
            "Reasoning ends with </think>\nand the answer follows.",
            "Use `a</think>\n` here.",
            "Example:\n```\nstep 1</think>\n```\nDone.",
            "Write <b>x</b></think> to close it.",
            "It ends in x</think>",
            "</think> is the closing tag.",
            "</think>",
            // A fence that opens on a list item line, indented or not.
            "1. ```text\n   step 1\n   </think>\n   ```\nDone.",
            "- ```text\n  step 1.</think>\n  ```\nDone.",
            "1. ```text\nstep 1\n</think>\n```\nDone.",
            "1. ```text\nstep 1.</think>\n```\nDone.",
            "- a\n    - ```\n      step 1.</think>\n      ```\nDone.",
            // A Markdown example with a fence of the same length in it.
            "Example:\n```markdown\n# Doc\n```python\nx = 1\n```\n</think>\n```\nDone.",
            "Example:\n```\n- ```sh\n  ls\n  ```\nstep 1.</think>\n```\nDone.",
            "~~~md\n~~~sh\nls\n~~~\n~~~sh\nls\n~~~\n</think>\n~~~\nDone.",
            // Indented code, with the tag after text.
            "Example:\n\n    step 1\n    step two</think>\n\nDone.",
            "Example:\n\n    step two.</think>\n\nDone.",
            "Example:\n\n\tstep two.</think>\n\nDone.",
            "-     step two.</think>\n\nDone.",
            // A block quote, with and without a fence.
            "> ```\n> step 1.</think>\n> ```\nDone.",
            "> ```\n> step 1\n> </think>\n> ```\nDone.",
            "> step 1.</think>\n\nDone.",
            "- > step 1</think>\n\nDone.",
            // The quote ends the first fence, so the second one is open.
            "> ```\n> a\n```\nstep 1.</think>\n```\nDone.",
            "~~~\nstep 1\n~~~</think>\n~~~\nDone.",
            // Code spans.
            "Use ``a.</think>`` here.",
            "``a.</think>``",
            "``a ` b.</think>\n`` ends it.",
            "Use `a\nb.</think>\nc` here.",
            "Use `a\n</think>\nc` here.",
            // Quotations.
            "\"Done.</think>\"",
            "'Done.</think>'",
            "“Done.</think>”",
            "It prints \"Done.</think>\nAnswer\".",
            "It prints “Done.\n</think>\nAnswer”.",
            // Emphasis, brackets, and prose that goes on after the tag.
            "**Done.</think>**",
            "It ends the block (a.</think>).",
            "| a.</think> | b |",
            "Stop at\n</think>, then parse.",
            "Wrap it in <think>\nstep 1\n</think>\ntags.",
            "Plain answer, 1 < 2, ending in </thi",
            "  \n<p>hello</p>",
        ] {
            let (text, reasoning) = split_at_every_offset(full);
            assert_eq!(text, full);
            assert!(reasoning.is_empty(), "{full:?}");
        }
    }

    /// The shapes that common models stream when the opening tag is in the chat
    /// template, by how each template and model joins the tag to the text.
    #[test]
    fn real_output_formats_are_split() {
        for (model, reasoning, tag_and_gap, answer) in [
            (
                "DeepSeek-R1-0528",
                "We need 6 * 7.\n\nThat is 42.\n",
                "</think>\n",
                "**42**",
            ),
            (
                "Qwen3-235B-A22B-Thinking-2507",
                "Okay, the user asks for `6 * 7`.\n\nSo 42.\n",
                "</think>\n\n",
                "The answer is **42**.",
            ),
            (
                "QwQ-32B",
                "Okay, so \\(6 \\times 7 = 42\\).\n",
                "</think>\n\n",
                "\\boxed{42}",
            ),
            (
                "MiniMax-M2",
                "The user wants a loop.\n\n```py\nfor i in x:\n    pass\n```\n\nGood.\n",
                "</think>\n\n",
                "```py\nfor i in x:\n    pass\n```",
            ),
            (
                "GLM-4.7",
                "1.  **Analyze:** multiply.\n2.  **Result:** 42.",
                "</think>",
                "The answer is 42.",
            ),
            (
                "GLM-4.7, heading",
                "1.  **Analyze:** multiply.\n\nWrite it down.",
                "</think>",
                "# Answer\n\n42",
            ),
            (
                "DeepSeek-V3.1, heading",
                "Hmm, they want a report. I'll structure it.",
                "</think>",
                "### Report\n\nDone.",
            ),
            (
                "DeepSeek-V3.1, code",
                "Hmm, a simple function is enough.",
                "</think>",
                "```python\nprint(42)\n```\nDone.",
            ),
            (
                "Nemotron-3-Nano, heading",
                "We need to answer.\n\nFinal code.",
                "</think>",
                "## Analysis\n\nDone.",
            ),
            (
                "Nemotron-3-Nano, code",
                "We need to answer.\nFinal code.\n",
                "</think>",
                "~~~c\nint x;\n~~~",
            ),
            (
                "Kimi-K2.5",
                "用户想知道结果。答案是四十二。",
                "</think>",
                "答案是 42。",
            ),
            ("CRLF gateway", "Plan.\r\n", "</think>\r\n\r\n", "Done"),
        ] {
            let full = format!("{reasoning}{tag_and_gap}{answer}");
            let (text, routed) = split_at_every_offset(&full);
            assert_eq!(routed, reasoning, "{model}");
            assert_eq!(text, answer, "{model}");
        }
    }

    #[test]
    fn unclear_text_after_the_closing_tag_stays_visible() {
        for full in [
            // One or two markers are a code span or strikethrough, not a fence.
            "Plan.</think>`x` is set.",
            "Plan.</think>``x`` is set.",
            "Plan.</think>~~x~~ y",
            "Plan.</think>``",
            // The text before the tag is not a finished sentence.
            "Close it with</think>## or not",
            "Close it with</think>```",
            // No reasoning to move.
            "</think>## Title",
            "Plan.</think> Answer",
            "Plan.</think>**Answer**",
        ] {
            let (text, reasoning) = split_at_every_offset(full);
            assert_eq!(text, full);
            assert!(reasoning.is_empty(), "{full:?}");
        }
    }

    /// Without an answer after the tag, the text before it is all the user gets.
    #[test]
    fn response_that_ends_at_the_closing_tag_stays_text() {
        for full in [
            "The closing tag is:\n</think>",
            "It is 42.</think>",
            "It is 42.\n</think>\n\n",
            "It is 42</think>\r\n \t\n",
            "</think>\n",
        ] {
            let (text, reasoning) = split_at_every_offset(full);
            assert_eq!(text, full);
            assert!(reasoning.is_empty(), "{full:?}");
        }
    }

    #[test]
    fn tool_call_after_the_closing_tag_ends_the_reasoning() {
        for (full, is_reasoning) in [
            ("Look it up.</think>", true),
            ("Look it up\n</think>", true),
            ("Look it up</think>\n\n", true),
            // The rule for what is not a delimiter still holds.
            ("Look up `</think>", false),
            ("Look up </think>", false),
            ("Look up </thi", false),
            ("Let me look.", false),
        ] {
            let mut splitter = ThinkTagSplitter::new();
            let mut out = Vec::new();
            splitter.push(full, &mut out);
            assert!(!out.contains(&ThinkSegment::TextWasReasoning), "{full:?}");
            splitter.finish_before_tool_call(&mut out);
            if is_reasoning {
                assert_eq!(
                    out.last(),
                    Some(&ThinkSegment::TextWasReasoning),
                    "{full:?}"
                );
            } else {
                assert_eq!(out, [ThinkSegment::Text(full.into())]);
            }
        }
    }

    /// Stop or an error can end the response at any byte. No text may be lost,
    /// and only the start of the answer may move it.
    #[test]
    fn response_cut_short_keeps_all_text() {
        let reasoning = "step 1\nIt is 42.";
        let full = format!("{reasoning}</think>\n\n## Answer");
        let answer_start = full.find("## Answer").expect("answer");
        for (cut, _) in full.char_indices().skip(1) {
            let received = &full[..cut];
            let (text, routed) = split_all(&[received]);
            if cut <= answer_start {
                assert_eq!((text.as_str(), routed.as_str()), (received, ""));
            } else {
                assert_eq!(routed, reasoning, "cut={cut}");
                assert_eq!(text, full[answer_start..cut], "cut={cut}");
            }
        }
    }

    #[test]
    fn long_reasoning_streams_and_is_split_without_being_buffered() {
        let line = "Let me check `x` in step 12 again.\n";
        let reasoning = line.repeat(1024 * 1024 / line.len());
        let mut s = ThinkTagSplitter::new();
        let mut out = Vec::new();
        for delta in reasoning.as_bytes().chunks(7) {
            out.clear();
            s.push(std::str::from_utf8(delta).expect("ASCII"), &mut out);
            assert_eq!(out.len(), 1, "text must stream");
            assert!(s.pending.len() < CLOSE_TAG.len());
            assert!(s.context.line.capacity() <= 4 * line.len());
        }
        out.clear();
        s.push("</think>\n\nAnswer", &mut out);
        assert_eq!(
            out,
            [
                ThinkSegment::TextWasReasoning,
                ThinkSegment::Text("Answer".into())
            ]
        );
    }

    #[test]
    fn unterminated_leading_partial_tag_and_whitespace_flush_as_text() {
        for input in ["<thi", "  <thi", "   \n"] {
            let (text, reasoning) = split_all(&[input]);
            assert_eq!(text, input);
            assert!(reasoning.is_empty());
        }
    }

    #[test]
    fn unclosed_leading_think_block_flushes_as_reasoning() {
        let (text, reasoning) = split_all(&["<think>\nstill thinking ", "</th"]);
        assert!(text.is_empty());
        assert_eq!(reasoning, "still thinking </th");
    }
}
