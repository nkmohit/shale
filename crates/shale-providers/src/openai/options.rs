//! Request parameters that some servers refuse, and how to recognize that.

use serde_json::Value;
use shale_core::provider::{ModelParams, ReasoningEffort};

use crate::catalog::is_openai_reasoning_model;
use crate::convert::bare_model;

/// Whether the server refused the request because the model cannot use tools. `lower` is the
/// lowercased server message.
pub(super) fn refuses_tools(lower: &str) -> bool {
    [
        // Ollama, `server/images.go`.
        "does not support tools",
        // Perplexity `sonar`.
        "tool calling is not supported for this model",
        // Groq.
        "`tool calling` is not supported with this model",
        // SiliconFlow, code 20037.
        "function call is not supported for this model",
    ]
    .iter()
    .any(|refusal| lower.contains(refusal))
}

/// Whether OpenAI's own API is expected to refuse `temperature` and `top_p` for
/// `model` at this reasoning effort.
///
/// Its reasoning models accept both only at effort `none`. Shale never sends
/// that effort, so it applies only to the families that default to it: GPT-5.1,
/// GPT-5.2 and GPT-5.4. OpenAI states the refusal for GPT-5, for these three, and
/// for GPT-6 Astra, GPT-6.1 and GPT-6.2. For the others, such as `o4-mini` or
/// `gpt-5.5`, it is inferred from the fact that they reason by default.
///
/// Sources (read 2026-12-24): the guides for `gpt-5.2`, `gpt-5.4`, `gpt-6-astra`
/// and `gpt-6.2-astra` under
/// <https://developers.openai.com/api/docs/guides/latest-model>.
pub(super) fn openai_refuses_sampling(model: &str, effort: Option<ReasoningEffort>) -> bool {
    let bare = bare_model(model);
    let reasons_only_on_request = ["gpt-5.1", "gpt-5.2", "gpt-5.4"]
        .iter()
        .any(|family| bare.starts_with(family));
    is_openai_reasoning_model(model) && (effort.is_some() || !reasons_only_on_request)
}

/// Parameters, by their Inspector names, that are set in `params` but are not
/// in the request `body`.
pub(super) fn params_missing_from(body: &Value, params: &ModelParams) -> Vec<&'static str> {
    [
        (params.temperature.is_some(), "temperature", TEMPERATURE),
        (params.top_p.is_some(), "top_p", TOP_P),
        (
            params.reasoning_effort.is_some(),
            "reasoning_effort",
            REASONING_EFFORT,
        ),
    ]
    .into_iter()
    .filter(|(is_set, field, _)| *is_set && body.get(field).is_none())
    .map(|(_, _, name)| name)
    .collect()
}

pub(super) const TEMPERATURE: &str = "Temperature";
pub(super) const TOP_P: &str = "Top-p";
const REASONING_EFFORT: &str = "Reasoning effort";

/// Name of the request field that limits the generated tokens.
///
/// OpenAI's reasoning models accept only `max_completion_tokens`. Many other
/// servers document only `max_tokens`, and some ignore unknown fields, so the
/// newer name would silently lift the limit there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenCap {
    MaxTokens,
    MaxCompletionTokens,
}

impl TokenCap {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }

    pub(super) const fn other(self) -> Self {
        match self {
            Self::MaxTokens => Self::MaxCompletionTokens,
            Self::MaxCompletionTokens => Self::MaxTokens,
        }
    }

    /// Whether `error_message` (lowercase) rejects this name. A message that
    /// also names the other field must name this one first, as in "Unsupported
    /// parameter: 'max_tokens' [...] Use 'max_completion_tokens' instead."
    pub(super) fn is_rejected_by(self, error_message: &str) -> bool {
        let named_first = match (
            error_message.find(self.name()),
            error_message.find(self.other().name()),
        ) {
            (Some(this), Some(other)) => this < other,
            (this, _) => this.is_some(),
        };
        named_first && says_unsupported(error_message)
    }
}

/// Whether `error_message` (lowercase) says that a parameter is not supported
/// at all, and not that its value is out of range. OpenAI also answers 400
/// after generating (and billing) tokens when the limit was too low: "Could not
/// finish the message because max_tokens or model output limit was reached."
pub(super) fn says_unsupported(error_message: &str) -> bool {
    const UNSUPPORTED: &[&str] = &[
        "unsupported",
        "not support",
        "n't support",
        "unrecognized",
        "unknown",
        "unexpected",
        "not permitted",
        "not allowed",
        "extra_forbidden",
        "deprecated",
    ];
    const OUT_OF_RANGE: &[&str] = &[
        "too large",
        "too small",
        "at most",
        "at least",
        "exceed",
        "limit",
        "maximum",
        "range",
        // Not a bare "must be", which also fits "'max_completion_tokens' must be
        // used instead".
        "must be less",
        "must be between",
        "must be <",
    ];
    let contains_any = |phrases: &[&str]| phrases.iter().any(|p| error_message.contains(p));
    contains_any(UNSUPPORTED) && !contains_any(OUT_OF_RANGE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OpenAiRequestOptions {
    pub(super) token_cap: TokenCap,
    pub(super) include_stream_options: bool,
    pub(super) include_tools: bool,
    /// Whether "none" may still be tried to turn thinking off for a minimized request.
    pub(super) allow_effort_none: bool,
    pub(super) include_reasoning_effort: bool,
    pub(super) include_temperature: bool,
    pub(super) include_top_p: bool,
    /// Whether assistant messages carry the reasoning captured from the model.
    pub(super) include_reasoning_replay: bool,
}

impl Default for OpenAiRequestOptions {
    fn default() -> Self {
        Self {
            token_cap: TokenCap::MaxTokens,
            include_stream_options: true,
            include_tools: true,
            allow_effort_none: true,
            include_reasoning_effort: true,
            include_temperature: true,
            include_top_p: true,
            include_reasoning_replay: true,
        }
    }
}
