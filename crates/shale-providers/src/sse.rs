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
}

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

/// Most response bytes held back while waiting for a `</think>` whose opening
/// tag was injected by the server's chat template. A tag ending beyond this
/// point is treated as text.
const MAX_IMPLICIT_THINK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ThinkState {
    /// Before the first non-whitespace content has been resolved.
    #[default]
    Leading,
    /// No leading `<think>` was seen, but the prefix may still turn out to be
    /// reasoning closed by a lone `</think>`. Everything so far is in `pending`.
    ImplicitOpen,
    /// Inside the leading `<think>…</think>` block.
    Inside,
    /// Past the leading think block (either none was present, or `</think>` closed it).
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
/// A splitter built with [`Self::with_implicit_open`] also recognizes
/// `reasoning…</think>answer`, which servers without a reasoning parser stream
/// when the chat template already contains the opening tag.
#[derive(Debug, Default)]
pub struct ThinkTagSplitter {
    state: ThinkState,
    pending: String,
    trim_leading: bool,
    allow_implicit_open: bool,
    /// Bytes of `pending` already searched for tags in `ImplicitOpen`, so that
    /// a long buffered prefix is not searched again for every delta.
    scanned: usize,
}

impl ThinkTagSplitter {
    /// Creates a splitter ready to inspect the start of a response.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a splitter that also accepts a missing opening tag.
    ///
    /// The kind of a response without a leading `<think>` is unknown until its
    /// first think tag, so its text is held back until that tag, the end of the
    /// response, or a 64 KiB limit. Use this only for responses that are likely
    /// to contain reasoning, because an ordinary answer does not stream while it
    /// is held back.
    #[must_use]
    pub fn with_implicit_open() -> Self {
        Self {
            allow_implicit_open: true,
            ..Self::default()
        }
    }

    /// Returns `true` while text is held back because it may be reasoning
    /// without an opening tag.
    #[must_use]
    pub fn is_holding_back(&self) -> bool {
        self.state == ThinkState::ImplicitOpen
    }

    /// Returns `true` while inside an open `<think>` block.
    #[must_use]
    pub const fn is_inside(&self) -> bool {
        matches!(self.state, ThinkState::Inside)
    }

    /// Feeds a content delta and appends routed segments to `out`.
    pub fn push(&mut self, input: &str, out: &mut Vec<ThinkSegment>) {
        if self.state == ThinkState::Done {
            self.emit(input, out);
            return;
        }
        if self.state == ThinkState::ImplicitOpen {
            self.pending.push_str(input);
            self.resolve_implicit_open(false, out);
            return;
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
                    if self.allow_implicit_open {
                        self.state = ThinkState::ImplicitOpen;
                        self.pending = rest.to_owned();
                        self.resolve_implicit_open(false, out);
                        break;
                    }
                    self.state = ThinkState::Done;
                    self.emit(rest, out);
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
                ThinkState::ImplicitOpen | ThinkState::Done => {
                    self.emit(rest, out);
                    break;
                }
            }
        }
    }

    /// Flushes any held-back partial tag as literal text of the current mode.
    pub fn finish(&mut self, out: &mut Vec<ThinkSegment>) {
        if self.state == ThinkState::ImplicitOpen {
            self.resolve_implicit_open(true, out);
        }
        let pending = std::mem::take(&mut self.pending);
        if self.state == ThinkState::Leading {
            self.state = ThinkState::Done;
        }
        self.emit(&pending, out);
    }

    /// Routes the buffered prefix once its first think tag, the size limit, or
    /// the end of the response (`at_end`) decides whether it was reasoning.
    fn resolve_implicit_open(&mut self, at_end: bool, out: &mut Vec<ThinkSegment>) {
        let mut from = self.scanned;
        while !self.pending.is_char_boundary(from) {
            from -= 1;
        }
        let unscanned = &self.pending[from..];
        let close = unscanned.find(CLOSE_TAG).map(|pos| from + pos);
        let open = unscanned.find(OPEN_TAG).map(|pos| from + pos);

        let role = match (close, open) {
            // An opening tag this late is a literal mention, so its closing tag is too.
            (_, Some(open)) if close.is_none_or(|close| open < close) => CloseTagRole::Literal,
            (Some(close), _) if close + CLOSE_TAG.len() <= MAX_IMPLICIT_THINK_BYTES => {
                close_tag_role(
                    &self.pending[..close],
                    &self.pending[close + CLOSE_TAG.len()..],
                    at_end,
                )
            }
            (Some(_), _) => CloseTagRole::Literal,
            (None, _) if at_end || self.pending.len() >= MAX_IMPLICIT_THINK_BYTES => {
                CloseTagRole::Literal
            }
            (None, _) => {
                // The tail may hold the start of a tag split across deltas.
                self.scanned = self.pending.len().saturating_sub(CLOSE_TAG.len() - 1);
                CloseTagRole::Undecided
            }
        };

        match (role, close) {
            (CloseTagRole::Undecided, _) => {}
            (CloseTagRole::Delimiter, Some(close)) => {
                let buffered = std::mem::take(&mut self.pending);
                let reasoning = &buffered[..close];
                if !reasoning.trim().is_empty() {
                    self.state = ThinkState::Inside;
                    self.trim_leading = true;
                    self.emit(reasoning, out);
                }
                self.state = ThinkState::Done;
                self.trim_leading = true;
                self.emit(&buffered[close + CLOSE_TAG.len()..], out);
            }
            _ => {
                let buffered = std::mem::take(&mut self.pending);
                self.state = ThinkState::Done;
                self.emit(&buffered, out);
            }
        }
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

/// Classifies the first `</think>` of a response from the text around it.
///
/// Models put the closing tag on its own line, directly after a sentence, or
/// directly after other text and before a line break. Anything else (code,
/// quotes, mid-sentence, or a line that ends with the tag as a separate word)
/// reads as a mention and stays visible: showing reasoning is a smaller fault
/// than hiding part of an answer.
fn close_tag_role(before: &str, after: &str, at_end: bool) -> CloseTagRole {
    let line_start = before.rfind('\n').map_or(0, |pos| pos + 1);
    let (previous_lines, line) = before.split_at(line_start);

    let in_code_span = line.matches('`').count() % 2 == 1;
    if in_code_span || ends_inside_code_fence(previous_lines) {
        return CloseTagRole::Literal;
    }
    if !line.trim().is_empty() {
        if line.ends_with(['.', '!', '?', '…', '。', '！', '？']) {
            return CloseTagRole::Delimiter;
        }
        if line.ends_with(char::is_whitespace) {
            return CloseTagRole::Literal;
        }
        return match after.chars().next() {
            Some('\n' | '\r') => CloseTagRole::Delimiter,
            None if !at_end => CloseTagRole::Undecided,
            _ => CloseTagRole::Literal,
        };
    }
    // Four spaces or a tab make an indented code block.
    if line.starts_with("    ") || line.contains('\t') {
        return CloseTagRole::Literal;
    }
    let no_reasoning = before.trim().is_empty();
    match after.chars().next() {
        Some('\n' | '\r') => CloseTagRole::Delimiter,
        // "</think> is the closing tag" is prose that starts a line.
        Some(next) if no_reasoning || next.is_whitespace() => CloseTagRole::Literal,
        Some(_) => CloseTagRole::Delimiter,
        None if !at_end => CloseTagRole::Undecided,
        // A response of only `</think>` has nothing to hide.
        None if no_reasoning => CloseTagRole::Literal,
        None => CloseTagRole::Delimiter,
    }
}

/// Returns `true` when `text` (whole lines) leaves a Markdown code fence open.
fn ends_inside_code_fence(text: &str) -> bool {
    let mut open_fence: Option<(char, usize)> = None;
    for line in text.lines().map(str::trim) {
        let Some(marker) = line.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            continue;
        };
        let info = line.trim_start_matches(marker);
        let marker_len = line.len() - info.len();
        match open_fence {
            Some((open_marker, open_len)) => {
                if marker == open_marker && marker_len >= open_len && info.is_empty() {
                    open_fence = None;
                }
            }
            // A backtick in the info string means an inline span such as ```x```.
            None if marker_len >= 3 && !(marker == '`' && info.contains('`')) => {
                open_fence = Some((marker, marker_len));
            }
            None => {}
        }
    }
    open_fence.is_some()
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
        split_with(ThinkTagSplitter::new(), chunks)
    }

    fn split_with(mut s: ThinkTagSplitter, chunks: &[&str]) -> (String, String) {
        let mut out = Vec::new();
        for c in chunks {
            s.push(c, &mut out);
        }
        s.finish(&mut out);
        let mut text = String::new();
        let mut reasoning = String::new();
        for seg in out {
            match seg {
                ThinkSegment::Text(t) => text.push_str(&t),
                ThinkSegment::Reasoning(r) => reasoning.push_str(&r),
            }
        }
        (text, reasoning)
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

    /// Splits `full` in one delta, at every offset, and per character, with a
    /// missing opening tag allowed, and requires the same result each time.
    fn split_implicit(full: &str) -> (String, String) {
        let split = |chunks: &[&str]| split_with(ThinkTagSplitter::with_implicit_open(), chunks);
        let whole = split(&[full]);
        for (cut, _) in full.char_indices() {
            assert_eq!(split(&[&full[..cut], &full[cut..]]), whole, "cut={cut}");
        }
        let chars: Vec<String> = full.chars().map(String::from).collect();
        let refs: Vec<&str> = chars.iter().map(String::as_str).collect();
        assert_eq!(split(&refs), whole);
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
            ("Cut off\n</think>", "Cut off\n", ""),
            ("</think>\n\nNo reasoning", "", "No reasoning"),
            (
                "Try `x`:\n```rust\nlet x = 1;\n```\nGood.\n</think>\n\nUse `</think>`.",
                "Try `x`:\n```rust\nlet x = 1;\n```\nGood.\n",
                "Use `</think>`.",
            ),
            // A complete leading block behaves as it does without the option.
            ("<think>\nPlan.\n</think>\n\nDone", "Plan.\n", "Done"),
        ] {
            let (text, reasoning) = split_implicit(full);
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
            "Wrap it in <think>\nstep 1\n</think>\ntags.",
            "Plain answer, 1 < 2, ending in </thi",
            "  \n<p>hello</p>",
        ] {
            let (text, reasoning) = split_implicit(full);
            assert_eq!(text, full);
            assert!(reasoning.is_empty(), "{full:?}");
        }
    }

    #[test]
    fn implicit_reasoning_buffer_is_bounded() {
        let suffix = "\n</think>\n\nAnswer";
        let fits = "a".repeat(MAX_IMPLICIT_THINK_BYTES - 1 - CLOSE_TAG.len());
        let too_long = format!("{fits}a");
        for chunk_len in [1, 7, usize::MAX] {
            for (prefix, is_reasoning) in [(&fits, true), (&too_long, false)] {
                let full = format!("{prefix}{suffix}");
                let chunks: Vec<&str> = full
                    .as_bytes()
                    .chunks(chunk_len.min(full.len()))
                    .map(|chunk| std::str::from_utf8(chunk).expect("ASCII"))
                    .collect();
                let (text, reasoning) = split_with(ThinkTagSplitter::with_implicit_open(), &chunks);
                if is_reasoning {
                    assert_eq!(reasoning.len(), prefix.len() + 1);
                    assert_eq!(text, "Answer");
                } else {
                    assert!(reasoning.is_empty());
                    assert_eq!(text, full);
                }
            }
        }

        // Once the limit is reached, text streams again without waiting for the end.
        let mut s = ThinkTagSplitter::with_implicit_open();
        let mut out = Vec::new();
        s.push(&"a".repeat(MAX_IMPLICIT_THINK_BYTES - 1), &mut out);
        assert!(out.is_empty());
        s.push("a", &mut out);
        s.push("b", &mut out);
        let expected = format!("{}b", "a".repeat(MAX_IMPLICIT_THINK_BYTES));
        assert_eq!(out, vec![ThinkSegment::Text(expected)]);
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
