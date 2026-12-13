//! Fast, zero-dependency token and context-window budget estimator.
//!
//! Provides a sub-microsecond single-pass heuristic tuned for English prose, source
//! code, punctuation/operators, numeric literals, and non-ASCII Unicode (including
//! CJK and emoji) without bundling a multi-megabyte BPE vocabulary table.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tree::{AttachmentKind, Message};

/// Approximate framing overhead per chat message (role header and turn delimiters).
pub const MESSAGE_OVERHEAD_TOKENS: usize = 4;

/// Baseline token estimate for an attached image tile when exact provider image
/// dimensions are not decoded in `shale-core`.
pub const IMAGE_ATTACHMENT_ESTIMATE_TOKENS: usize = 256;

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
    if text.is_empty() {
        return 0;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RunKind {
        None,
        AsciiAlpha,
        AsciiDigit,
        AsciiPunct,
        Space,
        NonAsciiTwoByte,
    }

    let mut tokens = 0usize;
    let mut run_kind = RunKind::None;
    let mut run_len = 0usize;

    let flush = |kind: RunKind, len: usize, acc: &mut usize| {
        if len == 0 {
            return;
        }
        let add = match kind {
            RunKind::None => 0,
            RunKind::AsciiAlpha => {
                if len <= 8 {
                    1
                } else {
                    len.div_ceil(5)
                }
            }
            RunKind::AsciiDigit => len.div_ceil(3),
            RunKind::AsciiPunct => len.div_ceil(2),
            // A single space usually merges into the following word token; longer
            // indentation runs contribute ~1 token per 4 spaces.
            RunKind::Space => len.saturating_sub(1) / 4,
            // 2-byte UTF-8 runs (accented Latin, Cyrillic, Greek, Arabic) average ~2-3 chars/token.
            RunKind::NonAsciiTwoByte => len.div_ceil(2),
        };
        *acc = acc.saturating_add(add);
    };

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
                        flush(run_kind, run_len, &mut tokens);
                        run_kind = RunKind::AsciiAlpha;
                        run_len = 1;
                    }
                }
                b'0'..=b'9' => {
                    if run_kind == RunKind::AsciiDigit {
                        run_len += 1;
                    } else {
                        flush(run_kind, run_len, &mut tokens);
                        run_kind = RunKind::AsciiDigit;
                        run_len = 1;
                    }
                }
                b' ' => {
                    if run_kind == RunKind::Space {
                        run_len += 1;
                    } else {
                        flush(run_kind, run_len, &mut tokens);
                        run_kind = RunKind::Space;
                        run_len = 1;
                    }
                }
                b'\t' => {
                    flush(run_kind, run_len, &mut tokens);
                    run_kind = RunKind::None;
                    run_len = 0;
                    tokens = tokens.saturating_add(1);
                }
                b'\n' => {
                    flush(run_kind, run_len, &mut tokens);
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
                        flush(run_kind, run_len, &mut tokens);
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
                        flush(run_kind, run_len, &mut tokens);
                        run_kind = RunKind::NonAsciiTwoByte;
                        run_len = 1;
                    }
                }
                3 => {
                    // CJK ideographs, Kana, Hangul, and technical symbols: ~1 token per char.
                    flush(run_kind, run_len, &mut tokens);
                    run_kind = RunKind::None;
                    run_len = 0;
                    tokens = tokens.saturating_add(1);
                }
                _ => {
                    // 4-byte UTF-8 (emoji, supplementary planes): typically ~2 tokens per char.
                    flush(run_kind, run_len, &mut tokens);
                    run_kind = RunKind::None;
                    run_len = 0;
                    tokens = tokens.saturating_add(2);
                }
            }
            i = i.saturating_add(char_width);
        }
    }

    flush(run_kind, run_len, &mut tokens);
    tokens.max(1)
}

/// Estimates the total token footprint of a single [`Message`], including per-message
/// framing overhead, body text, optional reasoning text, tool call payloads, and
/// attachment estimates.
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> usize {
    let mut total = MESSAGE_OVERHEAD_TOKENS;
    total = total.saturating_add(estimate_tokens(&message.content));

    if let Some(reasoning) = message.reasoning.as_deref() {
        total = total.saturating_add(estimate_tokens(reasoning));
    }

    for tool_call in &message.tool_calls {
        total = total.saturating_add(4);
        total = total.saturating_add(estimate_tokens(&tool_call.server_id));
        total = total.saturating_add(estimate_tokens(&tool_call.tool_name));
        total = total.saturating_add(estimate_json_tokens(&tool_call.arguments));
        if let Some(output) = &tool_call.output {
            total = total.saturating_add(estimate_tokens(&output.content));
        }
    }

    for attachment in &message.attachments {
        let est = match attachment.kind {
            AttachmentKind::Image => IMAGE_ATTACHMENT_ESTIMATE_TOKENS,
            AttachmentKind::File | AttachmentKind::TextSnippet => {
                let name_tokens = estimate_tokens(&attachment.name);
                let content_tokens =
                    usize::try_from(attachment.size_bytes / 4).unwrap_or(usize::MAX);
                name_tokens.saturating_add(content_tokens)
            }
        };
        total = total.saturating_add(est);
    }

    total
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
