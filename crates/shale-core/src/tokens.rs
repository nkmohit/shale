//! Fast, zero-dependency token and context-window budget estimator.
//!
//! Provides a sub-microsecond single-pass heuristic tuned for English prose, source
//! code, punctuation/operators, numeric literals, and non-ASCII Unicode (including
//! CJK and emoji) without bundling a multi-megabyte BPE vocabulary table.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::image_tokens::{ImageSize, ImageTokenRule};
use crate::mcp::McpToolSpec;
use crate::tree::{Attachment, AttachmentKind, Message};

/// Approximate framing overhead per chat message (role header and turn delimiters).
pub const MESSAGE_OVERHEAD_TOKENS: usize = 4;

/// Token estimate for an image known only by name, such as one from an imported chat.
///
/// Its pixels cannot be sent, so this is only a small allowance. Images that carry their
/// data are estimated by [`ImageTokenRule`].
pub const IMAGE_ATTACHMENT_ESTIMATE_TOKENS: usize = 256;

/// Maximum decoded byte size of a text attachment inlined into a provider prompt (512 KiB).
///
/// Shared with `shale_providers::convert::MAX_INLINE_TEXT_BYTES` and
/// [`crate::outside_text::format_attachment_text`] so context-budget estimates
/// never count truncated tail bytes that are never sent to the model.
pub const MAX_INLINE_TEXT_ATTACHMENT_BYTES: usize = 512 * 1024;

/// Framing of one tool definition: its JSON object, field names, and server prefix.
const TOOL_OVERHEAD_TOKENS: usize = 12;

/// Estimated token usage relative to a model's context window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextBudget {
    /// Total estimated tokens across the evaluated message path.
    pub used_tokens: usize,
    /// Remaining tokens before reaching `context_window` (saturates at `0`).
    pub remaining_tokens: usize,
    /// Target model context window size in tokens.
    pub context_window: u32,
    /// Fraction of the context window consumed (`used_tokens / context_window`).
    /// Returns `0.0` when `context_window == 0`, and may exceed `1.0` if over budget.
    pub utilization_ratio: f64,
}

impl ContextBudget {
    /// Returns `true` when estimated usage exceeds the configured `context_window`.
    #[must_use]
    pub const fn is_over_budget(&self) -> bool {
        self.used_tokens > self.context_window as usize
    }

    /// Returns `true` when `utilization_ratio` meets or exceeds `threshold` (e.g. `0.85`).
    #[must_use]
    pub fn is_near_limit(&self, threshold: f64) -> bool {
        self.utilization_ratio >= threshold
    }
}

/// Character class of the run currently being accumulated by [`TokenEstimator`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RunKind {
    #[default]
    None,
    AsciiAlpha,
    AsciiDigit,
    AsciiPunct,
    Space,
    NonAsciiTwoByte,
}

impl RunKind {
    /// Tokens contributed by a run of `len` consecutive characters of this class.
    const fn tokens(self, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        match self {
            Self::None => 0,
            Self::AsciiAlpha => {
                if len <= 8 {
                    1
                } else {
                    len.div_ceil(5)
                }
            }
            Self::AsciiDigit => len.div_ceil(3),
            Self::AsciiPunct => len.div_ceil(2),
            // A single space usually merges into the following word token; longer
            // indentation runs contribute ~1 token per 4 spaces.
            Self::Space => len.saturating_sub(1) / 4,
            // 2-byte UTF-8 runs (accented Latin, Cyrillic, Greek, Arabic) average ~2-3 chars/token.
            Self::NonAsciiTwoByte => len.div_ceil(2),
        }
    }
}

/// Resumable form of [`estimate_tokens`] for text that arrives in pieces.
///
/// Each [`Self::push_str`] costs `O(|text|)` regardless of how much was pushed before,
/// and [`Self::tokens`] always equals `estimate_tokens` of the concatenated pieces. The
/// run in progress is carried across calls, so a word split between two streaming deltas
/// is counted once, which summing `estimate_tokens` per delta would get wrong.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenEstimator {
    /// Tokens from every run that has already ended.
    closed_tokens: usize,
    run_kind: RunKind,
    run_len: usize,
    byte_len: usize,
}

impl TokenEstimator {
    /// Creates an estimator that has already consumed `text`.
    #[must_use]
    pub fn from_text(text: &str) -> Self {
        let mut estimator = Self::default();
        estimator.push_str(text);
        estimator
    }

    /// Total UTF-8 bytes consumed so far.
    #[must_use]
    pub const fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// Estimated tokens of all text consumed so far, in `O(1)`.
    #[must_use]
    pub fn tokens(&self) -> usize {
        if self.byte_len == 0 {
            return 0;
        }
        self.closed_tokens
            .saturating_add(self.run_kind.tokens(self.run_len))
            .max(1)
    }

    /// Consumes the next piece of text in a single allocation-free pass.
    pub fn push_str(&mut self, text: &str) {
        let mut tokens = self.closed_tokens;
        let mut run_kind = self.run_kind;
        let mut run_len = self.run_len;

        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                match b {
                    b'a'..=b'z' | b'A'..=b'Z' => {
                        if run_kind == RunKind::AsciiAlpha {
                            run_len += 1;
                        } else {
                            tokens = tokens.saturating_add(run_kind.tokens(run_len));
                            run_kind = RunKind::AsciiAlpha;
                            run_len = 1;
                        }
                    }
                    b'0'..=b'9' => {
                        if run_kind == RunKind::AsciiDigit {
                            run_len += 1;
                        } else {
                            tokens = tokens.saturating_add(run_kind.tokens(run_len));
                            run_kind = RunKind::AsciiDigit;
                            run_len = 1;
                        }
                    }
                    b' ' => {
                        if run_kind == RunKind::Space {
                            run_len += 1;
                        } else {
                            tokens = tokens.saturating_add(run_kind.tokens(run_len));
                            run_kind = RunKind::Space;
                            run_len = 1;
                        }
                    }
                    b'\t' => {
                        tokens = tokens.saturating_add(run_kind.tokens(run_len));
                        run_kind = RunKind::None;
                        run_len = 0;
                        tokens = tokens.saturating_add(1);
                    }
                    b'\n' => {
                        tokens = tokens.saturating_add(run_kind.tokens(run_len));
                        run_kind = RunKind::None;
                        run_len = 0;
                        tokens = tokens.saturating_add(1);
                    }
                    b'\r' => {
                        // Carriage returns pair with `\n` in CRLF; do not double-count.
                    }
                    _ => {
                        if run_kind == RunKind::AsciiPunct {
                            run_len += 1;
                        } else {
                            tokens = tokens.saturating_add(run_kind.tokens(run_len));
                            run_kind = RunKind::AsciiPunct;
                            run_len = 1;
                        }
                    }
                }
                i += 1;
            } else {
                // Decode UTF-8 sequence length from the leading byte (input is valid `&str`).
                let char_width = if b < 0xE0 {
                    2
                } else if b < 0xF0 {
                    3
                } else {
                    4
                };
                match char_width {
                    2 => {
                        if run_kind == RunKind::NonAsciiTwoByte {
                            run_len += 1;
                        } else {
                            tokens = tokens.saturating_add(run_kind.tokens(run_len));
                            run_kind = RunKind::NonAsciiTwoByte;
                            run_len = 1;
                        }
                    }
                    3 => {
                        // CJK ideographs, Kana, Hangul, and technical symbols: ~1 token per char.
                        tokens = tokens.saturating_add(run_kind.tokens(run_len));
                        run_kind = RunKind::None;
                        run_len = 0;
                        tokens = tokens.saturating_add(1);
                    }
                    _ => {
                        // 4-byte UTF-8 (emoji, supplementary planes): typically ~2 tokens per char.
                        tokens = tokens.saturating_add(run_kind.tokens(run_len));
                        run_kind = RunKind::None;
                        run_len = 0;
                        tokens = tokens.saturating_add(2);
                    }
                }
                i = i.saturating_add(char_width);
            }
        }

        self.closed_tokens = tokens;
        self.run_kind = run_kind;
        self.run_len = run_len;
        self.byte_len = self.byte_len.saturating_add(text.len());
    }
}

/// Estimates the BPE token count of `text` in a single allocation-free `O(N)` pass.
///
/// Tuned for modern BPE tokenizers (cl100k / o200k / Claude / Gemini):
/// - Short/medium ASCII words (`<= 6` chars) map to 1 token; longer words split at ~4–5 chars.
/// - Digit runs group in chunks of up to 3 digits per token.
/// - Punctuation/operator runs (common in code) group at ~2 characters per token.
/// - Single inter-word spaces fold into adjacent tokens; indentation runs and newlines contribute tokens.
/// - Non-ASCII multibyte characters scale by UTF-8 script density (2-byte Latin/Cyrillic/Greek,
///   3-byte CJK/symbols, 4-byte emoji).
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    TokenEstimator::from_text(text).tokens()
}

/// Estimates the prompt token footprint of a single [`Attachment`].
///
/// Mirrors what Shale providers actually transmit in a request:
/// - Attachments with neither `data_base64` nor a `path`, such as those of imported chats,
///   are only a record of a file. Nothing can be sent for them, so they contribute `0` tokens.
/// - [`AttachmentKind::Image`] with inline data is estimated from the width and height in its
///   header with the default [`ImageTokenRule`], which errs on the high side. Use
///   [`estimate_attachment_tokens_for`] when the model is known.
/// - [`AttachmentKind::File`] and [`AttachmentKind::TextSnippet`] with inline `data_base64`
///   decode up to [`MAX_INLINE_TEXT_ATTACHMENT_BYTES`] and count tokens from the extracted
///   UTF-8 text; binary payloads (containing NUL bytes or invalid UTF-8, such as PDFs or
///   archives) are never sent verbatim by providers and contribute `0` tokens.
/// - Attachments known only by `path` (`data_base64 == None`) use a per-MIME heuristic: textual
///   files are estimated from `size_bytes` capped at [`MAX_INLINE_TEXT_ATTACHMENT_BYTES`],
///   image MIME types use [`IMAGE_ATTACHMENT_ESTIMATE_TOKENS`], and non-text binary files
///   (such as `application/pdf`, `application/zip`, audio, video, or `application/octet-stream`)
///   contribute `0` tokens instead of raw `size_bytes / 4`.
#[must_use]
pub fn estimate_attachment_tokens(attachment: &Attachment) -> usize {
    estimate_attachment_tokens_for(attachment, ImageTokenRule::default())
}

/// Same as [`estimate_attachment_tokens`] with the image rule of the model in use.
///
/// Reads the image header on every call. Code that runs on each frame should keep the
/// [`ImageSize`] and call [`ImageTokenRule::tokens`] instead.
#[must_use]
pub fn estimate_attachment_tokens_for(attachment: &Attachment, rule: ImageTokenRule) -> usize {
    if attachment.data_base64.is_none()
        && attachment.blob_sha256.is_none()
        && attachment.path.is_none()
    {
        return 0;
    }
    if let Some(data) = inline_image_data(attachment) {
        return rule.tokens(ImageSize::from_base64(data));
    }
    match attachment.kind {
        AttachmentKind::Image => IMAGE_ATTACHMENT_ESTIMATE_TOKENS,
        AttachmentKind::File | AttachmentKind::TextSnippet => {
            if attachment.is_pdf() {
                return 0;
            }
            if let Some(raw_b64) = attachment.data_base64.as_deref() {
                return decode_inline_text_prefix(raw_b64).map_or(0, |text| {
                    estimate_tokens(&attachment.name).saturating_add(estimate_tokens(&text))
                });
            }

            if is_image_mime(&attachment.mime_type) {
                return IMAGE_ATTACHMENT_ESTIMATE_TOKENS;
            }

            if !is_textual_attachment(attachment) {
                return 0;
            }

            let name_tokens = estimate_tokens(&attachment.name);
            let capped_bytes = attachment
                .size_bytes
                .min(MAX_INLINE_TEXT_ATTACHMENT_BYTES as u64);
            let content_tokens = usize::try_from(capped_bytes / 4).unwrap_or(usize::MAX);
            name_tokens.saturating_add(content_tokens)
        }
    }
}

/// Returns the base64 data of an image attachment that is sent to the model as pixels.
#[must_use]
pub fn inline_image_data(attachment: &Attachment) -> Option<&str> {
    attachment
        .data_base64
        .as_deref()
        .filter(|data| attachment.kind == AttachmentKind::Image && !data.trim().is_empty())
}

/// Estimates the tokens that the definitions of `tools` add to every request.
#[must_use]
pub fn estimate_tool_schema_tokens(tools: &[McpToolSpec]) -> usize {
    tools.iter().fold(0usize, |total, tool| {
        total
            .saturating_add(TOOL_OVERHEAD_TOKENS)
            .saturating_add(estimate_tokens(&tool.server_id))
            .saturating_add(estimate_tokens(&tool.name))
            .saturating_add(estimate_tokens(&tool.description))
            .saturating_add(estimate_json_tokens(&tool.input_schema))
    })
}

/// Estimates the total prompt token footprint of a single [`Message`], including
/// per-message framing overhead, body text, in-flight reasoning text, tool call
/// payloads, and attachment estimates.
///
/// Prior-turn reasoning (`message.reasoning` on completed, cancelled, or errored
/// messages) is excluded because most requests do not re-send it. Reasoning that
/// OpenAI-compatible providers replay on tool rounds is counted from
/// [`ToolCallRecord::provider_state`](crate::mcp::ToolCallRecord::provider_state).
/// While a message is in-flight (`message.status.is_in_progress()`),
/// `message.reasoning` already covers all of its rounds and is counted instead.
///
/// The estimate depends on the message alone, so it cannot see the target of the
/// next request. It stays too high after a switch to another model or provider, which
/// gets no replayed reasoning, and too low for DeepSeek's API with tools enabled, which
/// also gets the reasoning of messages without tool calls.
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> usize {
    message_tokens(message, estimate_attachment_tokens)
}

/// Same as [`estimate_message_tokens`] with the image rule of the model in use.
#[must_use]
pub fn estimate_message_tokens_for(message: &Message, rule: ImageTokenRule) -> usize {
    message_tokens(message, |attachment| {
        estimate_attachment_tokens_for(attachment, rule)
    })
}

/// Same as [`estimate_message_tokens`] without the images that carry data, for callers that
/// count those separately because their cost changes with the selected model.
#[must_use]
pub fn estimate_message_tokens_without_images(message: &Message) -> usize {
    message_tokens(message, |attachment| {
        if inline_image_data(attachment).is_some() {
            0
        } else {
            estimate_attachment_tokens(attachment)
        }
    })
}

fn message_tokens(message: &Message, attachment_tokens: impl Fn(&Attachment) -> usize) -> usize {
    let mut total = MESSAGE_OVERHEAD_TOKENS;
    total = total.saturating_add(estimate_tokens(&message.content));

    let in_progress = message.status.is_in_progress();
    if in_progress && let Some(reasoning) = message.reasoning.as_deref() {
        total = total.saturating_add(estimate_tokens(reasoning));
    }

    for tool_call in &message.tool_calls {
        total = total.saturating_add(4);
        total = total.saturating_add(estimate_tokens(&tool_call.server_id));
        total = total.saturating_add(estimate_tokens(&tool_call.tool_name));
        total = total.saturating_add(estimate_json_tokens(&tool_call.arguments));
        if let Some(output) = &tool_call.output {
            total = total.saturating_add(estimate_tokens(&output.content));
            total = total.saturating_add(
                output
                    .images()
                    .count()
                    .saturating_mul(IMAGE_ATTACHMENT_ESTIMATE_TOKENS),
            );
        }
        // Only one call of each round holds the state, so a round counts once.
        if !in_progress && let Some(state) = &tool_call.provider_state {
            total = total.saturating_add(estimate_replayed_reasoning_tokens(state));
        }
    }

    for attachment in &message.attachments {
        total = total.saturating_add(attachment_tokens(attachment));
    }

    total
}

/// Estimates the reasoning that OpenAI-compatible providers replay from `state`.
///
/// Servers may stream the same reasoning both as plain text and as structured
/// `reasoning_details`, so the larger of the two is counted, not their sum.
fn estimate_replayed_reasoning_tokens(state: &Value) -> usize {
    let text_tokens = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map_or(0, estimate_tokens)
    };
    let plain = text_tokens(state, "reasoning_content").max(text_tokens(state, "reasoning"));
    let details = state
        .get("reasoning_details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|detail| ["text", "summary", "data"].map(|key| text_tokens(detail, key)))
        .fold(0usize, usize::saturating_add);
    plain.max(details)
}

/// Estimates aggregate context-window utilization across an ordered message `path`.
#[must_use]
pub fn estimate_context_usage(path: &[&Message], context_window: u32) -> ContextBudget {
    let mut used_tokens = 0usize;
    for msg in path {
        used_tokens = used_tokens.saturating_add(estimate_message_tokens(msg));
    }

    let window_usize = context_window as usize;
    let remaining_tokens = window_usize.saturating_sub(used_tokens);
    let utilization_ratio = if context_window == 0 {
        0.0
    } else {
        used_tokens as f64 / f64::from(context_window)
    };

    ContextBudget {
        used_tokens,
        remaining_tokens,
        context_window,
        utilization_ratio,
    }
}

/// Estimates the exact next-turn [`ContextBudget`] for a prompt consisting of an
/// optional system prompt, the active conversation message `path`, the current
/// `draft_text`, and any staged `draft_attachments`.
///
/// Unlike summing cumulative historical `usage.input_tokens` across turns, this
/// counts each message on the active path once and never double-counts prior
/// prompt history.
#[must_use]
pub fn estimate_next_turn_budget(
    system_prompt: Option<&str>,
    path: &[&Message],
    draft_text: &str,
    draft_attachments: &[Attachment],
    context_window: u32,
) -> ContextBudget {
    let window_budget = crate::context_budget::calculate_context_budget(
        system_prompt,
        path,
        draft_text,
        draft_attachments,
        context_window as usize,
    );
    let utilization_ratio = if context_window == 0 {
        0.0
    } else {
        window_budget.used_tokens as f64 / f64::from(context_window)
    };
    ContextBudget {
        used_tokens: window_budget.used_tokens,
        remaining_tokens: window_budget.remaining_tokens,
        context_window,
        utilization_ratio,
    }
}

/// Estimates the USD cost for a single upcoming turn given the provider, model ID,
/// estimated input token count, and expected/maximum output token count.
///
/// Returns `Some(0.0)` for local providers (Ollama, LM Studio) and `None` when
/// pricing is unknown for a custom remote model.
#[must_use]
pub fn estimate_turn_cost_usd(
    provider: crate::provider::ProviderKind,
    model_id: &str,
    estimated_input_tokens: usize,
    max_output_tokens: u32,
) -> Option<f64> {
    let usage = crate::provider::TokenUsage {
        input_tokens: u64::try_from(estimated_input_tokens).unwrap_or(u64::MAX),
        output_tokens: u64::from(max_output_tokens),
        ..crate::provider::TokenUsage::default()
    };
    crate::provider::estimate_cost_for_model(provider, model_id, &usage)
}

/// Iterative (stack-safe) token estimator for arbitrary JSON values.
fn estimate_json_tokens(root: &Value) -> usize {
    let mut stack = vec![root];
    let mut tokens = 0usize;

    while let Some(val) = stack.pop() {
        match val {
            Value::Null | Value::Bool(_) => {
                tokens = tokens.saturating_add(1);
            }
            Value::Number(num) => {
                let approx = if let Some(u) = num.as_u64() {
                    if u < 1_000 { 1 } else { 2 }
                } else {
                    2
                };
                tokens = tokens.saturating_add(approx);
            }
            Value::String(s) => {
                tokens = tokens.saturating_add(estimate_tokens(s).saturating_add(1));
            }
            Value::Array(items) => {
                tokens = tokens.saturating_add(1);
                for item in items {
                    stack.push(item);
                }
            }
            Value::Object(map) => {
                tokens = tokens.saturating_add(1);
                for (key, value) in map {
                    tokens = tokens.saturating_add(estimate_tokens(key).saturating_add(1));
                    stack.push(value);
                }
            }
        }
    }

    tokens
}

fn normalized_mime(raw: &str) -> &str {
    raw.split(';').next().unwrap_or("").trim()
}

fn is_image_mime(mime_type: &str) -> bool {
    normalized_mime(mime_type)
        .split_once('/')
        .is_some_and(|(top, sub)| top.eq_ignore_ascii_case("image") && !sub.is_empty())
}

#[must_use]
pub fn is_textual_attachment(attachment: &Attachment) -> bool {
    if attachment.kind == AttachmentKind::TextSnippet {
        return true;
    }

    let mime = normalized_mime(&attachment.mime_type);
    if !mime.is_empty() {
        if let Some((top, sub)) = mime.split_once('/') {
            if top.eq_ignore_ascii_case("text") && !sub.is_empty() {
                return true;
            }
            if top.eq_ignore_ascii_case("application") {
                let lower = sub.to_ascii_lowercase();
                if lower.ends_with("+json")
                    || lower.ends_with("+xml")
                    || matches!(
                        lower.as_str(),
                        "json"
                            | "xml"
                            | "javascript"
                            | "ecmascript"
                            | "typescript"
                            | "x-javascript"
                            | "x-typescript"
                            | "toml"
                            | "x-toml"
                            | "yaml"
                            | "x-yaml"
                            | "sql"
                            | "graphql"
                            | "x-sh"
                            | "x-shellscript"
                            | "x-python-code"
                            | "x-httpd-php"
                            | "x-www-form-urlencoded"
                    )
                {
                    return true;
                }
            }
        }
        return false;
    }

    has_textual_extension(&attachment.name)
}

fn has_textual_extension(filename: &str) -> bool {
    let Some((_, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "txt"
            | "md"
            | "markdown"
            | "rs"
            | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "sh"
            | "bash"
            | "zsh"
            | "sql"
            | "html"
            | "htm"
            | "css"
            | "go"
            | "c"
            | "h"
            | "cpp"
            | "cc"
            | "cxx"
            | "hpp"
            | "java"
            | "xml"
            | "csv"
            | "tsv"
            | "log"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
    )
}

pub(crate) const fn decode_base64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes up to `max_bytes` bytes from a standard padded base64 string and returns
/// `(text, truncated)` if the decoded prefix contains no NUL bytes and is valid UTF-8.
///
/// Stops decoding at `max_bytes` so oversized attachments never allocate unbounded memory,
/// and trims any trailing incomplete UTF-8 sequence when truncated.
pub(crate) fn decode_inline_text_prefix_with_limit(
    raw_b64: &str,
    max_bytes: usize,
) -> Option<(String, bool)> {
    if max_bytes == 0 {
        return None;
    }
    let trimmed = raw_b64.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return None;
    }

    let raw_bytes = trimmed.as_bytes();
    let max_b64_bytes = max_bytes.div_ceil(3).saturating_mul(4);
    let mut truncated = raw_bytes.len() > max_b64_bytes;
    let slice = if truncated {
        let prefix_len = (max_b64_bytes / 4) * 4;
        raw_bytes.get(..prefix_len)?
    } else {
        if !raw_bytes.len().is_multiple_of(4) {
            return None;
        }
        raw_bytes
    };

    let num_chunks = slice.len() / 4;
    let mut decoded = Vec::with_capacity(num_chunks.saturating_mul(3).min(max_bytes));

    for (chunk_idx, &[c0, c1, c2, c3]) in slice.as_chunks::<4>().0.iter().enumerate() {
        let is_last = chunk_idx + 1 == num_chunks;
        let v0 = decode_base64_val(c0)?;
        let v1 = decode_base64_val(c1)?;

        if c2 == b'=' {
            if !is_last || truncated || c3 != b'=' || (v1 & 0x0f) != 0 {
                return None;
            }
            let b0 = (v0 << 2) | (v1 >> 4);
            if b0 == 0 {
                return None;
            }
            decoded.push(b0);
        } else if c3 == b'=' {
            if !is_last || truncated {
                return None;
            }
            let v2 = decode_base64_val(c2)?;
            if (v2 & 0x03) != 0 {
                return None;
            }
            let b0 = (v0 << 2) | (v1 >> 4);
            let b1 = (v1 << 4) | (v2 >> 2);
            if b0 == 0 || b1 == 0 {
                return None;
            }
            decoded.push(b0);
            decoded.push(b1);
        } else {
            let v2 = decode_base64_val(c2)?;
            let v3 = decode_base64_val(c3)?;
            let b0 = (v0 << 2) | (v1 >> 4);
            let b1 = (v1 << 4) | (v2 >> 2);
            let b2 = (v2 << 6) | v3;
            if b0 == 0 || b1 == 0 || b2 == 0 {
                return None;
            }
            decoded.push(b0);
            decoded.push(b1);
            decoded.push(b2);
        }

        if decoded.len() > max_bytes {
            decoded.truncate(max_bytes);
            truncated = true;
            break;
        }
        if decoded.len() == max_bytes && !is_last {
            truncated = true;
            break;
        }
    }

    let text = if truncated {
        match std::str::from_utf8(&decoded) {
            Ok(s) => s.to_owned(),
            Err(err) if err.error_len().is_none() => decoded
                .get(..err.valid_up_to())
                .and_then(|valid| std::str::from_utf8(valid).ok())
                .map(str::to_owned)?,
            Err(_) => return None,
        }
    } else {
        String::from_utf8(decoded).ok()?
    };
    Some((text, truncated))
}

/// Decodes up to [`MAX_INLINE_TEXT_ATTACHMENT_BYTES`] from a standard base64 string
/// and returns it as UTF-8 text if it contains no NUL bytes and is valid UTF-8.
///
/// Mirrors [`crate::outside_text::format_attachment_text`] so token estimates match
/// the exact text payloads that providers inline into prompts.
fn decode_inline_text_prefix(raw_b64: &str) -> Option<String> {
    decode_inline_text_prefix_with_limit(raw_b64, MAX_INLINE_TEXT_ATTACHMENT_BYTES)
        .map(|(text, _)| text)
}
