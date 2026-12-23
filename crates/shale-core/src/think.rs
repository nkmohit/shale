//! Splitter for inline `<think>` reasoning in model output.
//!
//! Lives in the pure domain crate because both live provider streams and chat
//! history imports have to separate reasoning from the visible answer.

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
