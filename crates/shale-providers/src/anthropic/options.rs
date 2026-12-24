//! Request options, and how they change after a server has refused them.

pub(super) const fn anthropic_effort_str(
    effort: shale_core::provider::ReasoningEffort,
) -> &'static str {
    match effort {
        shale_core::provider::ReasoningEffort::Low => "low",
        shale_core::provider::ReasoningEffort::Medium => "medium",
        shale_core::provider::ReasoningEffort::High => "high",
    }
}

#[derive(Clone, Copy)]
pub(super) struct RequestOptions {
    pub(super) allow_temperature: bool,
    pub(super) allow_top_p: bool,
    pub(super) allow_thinking: bool,
    pub(super) allow_thinking_display: bool,
    pub(super) allow_output_config: bool,
    pub(super) allow_prior_turn_thinking: bool,
    pub(super) allow_thinking_blocks: bool,
    pub(super) allow_tool_images: bool,
    pub(super) allow_prompt_caching: bool,
    pub(super) max_tokens_override: Option<u32>,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            allow_temperature: true,
            allow_top_p: true,
            allow_thinking: true,
            allow_thinking_display: true,
            allow_output_config: true,
            allow_prior_turn_thinking: true,
            allow_thinking_blocks: true,
            allow_tool_images: true,
            allow_prompt_caching: true,
            max_tokens_override: None,
        }
    }
}

/// Parses Anthropic's reported per-model output token ceiling from HTTP 400
/// messages such as:
/// `max_tokens: 128000 > 64000, which is the maximum allowed number of output tokens for <model>`.
fn parse_anthropic_max_tokens_limit(lower: &str) -> Option<u32> {
    let idx = lower.find("max_tokens")?;
    let after_key = &lower[idx + "max_tokens".len()..];
    let (prefix, after_gt) = after_key.split_once('>')?;
    // Guard against matching an unrelated `>` far away in the message.
    if prefix.len() > 64 {
        return None;
    }
    let digits: String = after_gt
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let parsed = digits.parse::<u32>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Monotonically steps down an automatic default `max_tokens` when an upstream
/// Anthropic-compatible server rejects a generous default with HTTP 400.
const fn step_down_default_max_tokens(current: u32) -> Option<u32> {
    if current > 16_384 {
        Some(16_384)
    } else if current > 8_192 {
        Some(8_192)
    } else if current > 4_096 {
        Some(4_096)
    } else {
        None
    }
}

/// Chooses the next strictly smaller `max_tokens` to retry with after HTTP 400.
/// Prefers the exact ceiling reported by Anthropic (`max_tokens: N > LIMIT`)
/// whenever it is strictly below `current`, and falls back to the fixed ladder
/// (`16,384 -> 8,192 -> 4,096`) for proxies that omit a numeric limit when
/// `allow_blind_ladder` is `true`.
pub(super) fn next_step_down_max_tokens(
    current: u32,
    lower: &str,
    allow_blind_ladder: bool,
) -> Option<u32> {
    if let Some(reported) = parse_anthropic_max_tokens_limit(lower)
        && reported < current
    {
        return Some(reported);
    }
    if allow_blind_ladder {
        step_down_default_max_tokens(current)
    } else {
        None
    }
}

/// Returns `true` when an Anthropic HTTP 400 error message indicates a rejected
/// replayed `thinking` / `redacted_thinking` block (for example, a signature or
/// prefix-binding mismatch after `system` or `tools` changed between turns).
pub(super) fn is_thinking_block_replay_error(lower: &str) -> bool {
    let mentions_thinking = lower.contains("thinking") || lower.contains("redacted_thinking");
    if !mentions_thinking {
        return false;
    }
    lower.contains("signature")
        || lower.contains("bound to")
        || lower.contains("prefix")
        || lower.contains("cannot be modified")
        || lower.contains("modified")
        || lower.contains("thinking block")
        || lower.contains("redacted_thinking")
}
