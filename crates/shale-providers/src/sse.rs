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
#[derive(Debug)]
pub struct SseParser {
    /// Cap applied to both a single line and one event's accumulated data.
    max_event_bytes: usize,
    line: Vec<u8>,
    skip_lf: bool,
    first_line_done: bool,
    data: String,
    has_data: bool,
    event: Option<String>,
    last_id: Option<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::with_max_event_bytes(MAX_EVENT_BYTES)
    }
}

impl SseParser {
    /// Creates an empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an empty parser that accepts lines and events up to
    /// `max_event_bytes` instead of [`MAX_LINE_BYTES`] / [`MAX_EVENT_BYTES`].
    #[must_use]
    pub(crate) fn with_max_event_bytes(max_event_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            line: Vec::new(),
            skip_lf: false,
            first_line_done: false,
            data: String::new(),
            has_data: false,
            event: None,
            last_id: None,
        }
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
                if self.line.len().saturating_add(seg.len()) > self.max_event_bytes {
                    self.reset_buffers();
                    return Err(ProviderError::Protocol(format!(
                        "SSE line exceeds {} bytes",
                        self.max_event_bytes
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
            if self.line.len().saturating_add(seg.len()) > self.max_event_bytes {
                self.reset_buffers();
                return Err(ProviderError::Protocol(format!(
                    "SSE line exceeds {} bytes",
                    self.max_event_bytes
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
                if self.data.len().saturating_add(extra) > self.max_event_bytes {
                    self.reset_buffers();
                    return Err(ProviderError::Protocol(format!(
                        "SSE event data exceeds {} bytes",
                        self.max_event_bytes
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ThinkState {
    /// Before the first non-whitespace content has been resolved.
    #[default]
    Leading,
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
#[derive(Debug, Default)]
pub struct ThinkTagSplitter {
    state: ThinkState,
    pending: String,
    trim_leading: bool,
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
        if self.state == ThinkState::Done {
            self.emit(input, out);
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
                ThinkState::Done => {
                    self.emit(rest, out);
                    break;
                }
            }
        }
    }

    /// Flushes any held-back partial tag as literal text of the current mode.
    pub fn finish(&mut self, out: &mut Vec<ThinkSegment>) {
        let pending = std::mem::take(&mut self.pending);
        if self.state == ThinkState::Leading {
            self.state = ThinkState::Done;
        }
        self.emit(&pending, out);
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
        let mut s = ThinkTagSplitter::new();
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
