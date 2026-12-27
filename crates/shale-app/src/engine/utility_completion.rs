//! Short background completions (titles and branch summaries) that also work on reasoning models.

use std::sync::Arc;

use futures::StreamExt as _;
use shale_core::{
    ConversationId, KeepLoaded, Message, ModelParams, NotificationLevel, ProviderConfig,
    TokenUsage, is_quota_message_lower, is_rate_limit_message_lower,
};
use shale_providers::{
    ChatRequest, FinishReason, LlmProvider, PromptReuse, ProviderError, StreamPart,
    is_context_too_long_message,
};
use tokio_util::sync::CancellationToken;

use super::EngineState;
use super::local_runtime::{local_prompt_tokens, possible_overestimate};

/// Smallest output limit for a model that may think first. Local runtimes count thinking toward
/// `max_tokens`, so the 24 tokens a title needs would be spent before the title starts.
const MIN_REASONING_MAX_TOKENS: u32 = 512;

/// How much larger the output limit is for a model that may think first.
pub(super) const REASONING_MAX_TOKENS_FACTOR: u32 = 4;

/// Failure returned by a utility completion, keeping whether the prompt exceeded the model's
/// input limit so callers such as branch compaction can split and retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompletionError {
    pub(super) message: String,
    pub(super) prompt_too_long: bool,
}

impl CompletionError {
    pub(super) fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            prompt_too_long: false,
        }
    }

    pub(super) fn prompt_too_long(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            prompt_too_long: true,
        }
    }

    pub(super) fn from_provider(err: ProviderError) -> Self {
        let prompt_too_long = is_context_length_error(&err);
        Self {
            message: err.to_string(),
            prompt_too_long,
        }
    }
}

impl std::fmt::Display for CompletionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Returns `true` when `err` indicates the provider rejected the request because the prompt
/// exceeded the model's context window or input token limit.
pub(super) fn is_context_length_error(err: &ProviderError) -> bool {
    let (status, message) = match err {
        ProviderError::ContextLength { message } => {
            return !message.to_ascii_lowercase().contains("image");
        }
        ProviderError::Http { status, message } if matches!(status, 400 | 413 | 422) => {
            (*status, message)
        }
        _ => return false,
    };
    let lower = message.to_ascii_lowercase();
    if is_quota_message_lower(&lower) {
        return false;
    }
    let rate_limited = is_rate_limit_message_lower(&lower);
    if status == 413 && !lower.contains("image") && !rate_limited {
        return true;
    }
    if is_context_too_long_message(message) {
        return true;
    }
    const CONTEXT_NEEDLES: &[&str] = &[
        "context size",
        "max context",
        "input too long",
        "reduce the length of the messages",
    ];
    const AMBIGUOUS_NEEDLES: &[&str] = &[
        "prompt too large",
        "prompt exceeds",
        "prompt token limit",
        "prompt tokens limit",
        "input too large",
        "input token count",
        "exceeds model",
        "exceeds maximum token",
        "request too large",
        "request_too_large",
        "payload too large",
    ];
    CONTEXT_NEEDLES.iter().any(|needle| lower.contains(needle))
        || (!rate_limited
            && AMBIGUOUS_NEEDLES
                .iter()
                .any(|needle| lower.contains(needle)))
}

pub(super) struct UtilityCompletion {
    pub(super) model_id: String,
    pub(super) prompt: String,
    pub(super) params: ModelParams,
    /// Whether the model is known to reason. Such a model is asked not to from the start.
    pub(super) is_reasoning_model: bool,
    /// Context size and residency on an Ollama server.
    pub(super) local_runtime: (Option<u32>, KeepLoaded),
}

#[derive(Default)]
struct CollectedOutput {
    text: String,
    reasoning: String,
    finish_reason: Option<FinishReason>,
    refused: bool,
    error: Option<ProviderError>,
}

/// Runs `request` and returns the trimmed answer without any thinking.
///
/// When a model that was not known to reason spends the whole answer on thinking, the request is
/// repeated once with thinking minimized and a higher output limit. The usage of each request is
/// added to `reported`, also when it fails or this future is dropped.
///
/// # Errors
/// Returns a [`CompletionError`] when there is no complete, usable text — including refusals,
/// mid-stream errors after partial text, and replies truncated by `Length` or `ContextWindow`.
pub(super) async fn run_utility_completion(
    state: &Arc<EngineState>,
    cfg: &ProviderConfig,
    client: &dyn LlmProvider,
    request: UtilityCompletion,
    cancel: &CancellationToken,
    reported: &mut Vec<TokenUsage>,
) -> Result<String, CompletionError> {
    let mut minimize_reasoning = request.is_reasoning_model;
    loop {
        let output = collect_output(
            (state, cfg),
            client,
            &request,
            minimize_reasoning,
            cancel,
            reported,
        )
        .await?;
        if output.refused {
            return Err(CompletionError::other("the model refused to answer"));
        }
        // Check mid-stream errors before returning any text so partial replies are never accepted.
        if let Some(error) = output.error {
            return Err(CompletionError::from_provider(error));
        }
        if let Some(answer) = answer_without_thinking(&output) {
            // A reply cut off at the output cap or context window is incomplete and must not
            // replace a branch as if it were the full summary.
            return match output.finish_reason {
                Some(FinishReason::Length) => Err(CompletionError::other(
                    "the model hit its output limit before finishing",
                )),
                Some(FinishReason::ContextWindow) => Err(CompletionError::prompt_too_long(
                    "the model hit its context window before finishing",
                )),
                _ => Ok(answer),
            };
        }
        // Some providers hide thinking, so an empty answer that hit the limit counts as well.
        let only_thought = !output.reasoning.trim().is_empty()
            || matches!(
                output.finish_reason,
                Some(FinishReason::Length | FinishReason::ContextWindow)
            );
        if !only_thought {
            return Err(CompletionError::other("the model returned an empty answer"));
        }
        if minimize_reasoning {
            return Err(CompletionError::other(
                "the model only returned its thinking, not an answer",
            ));
        }
        minimize_reasoning = true;
    }
}

async fn collect_output(
    (state, cfg): (&Arc<EngineState>, &ProviderConfig),
    client: &dyn LlmProvider,
    request: &UtilityCompletion,
    minimize_reasoning: bool,
    cancel: &CancellationToken,
    reported: &mut Vec<TokenUsage>,
) -> Result<CollectedOutput, CompletionError> {
    let mut params = request.params.clone();
    if minimize_reasoning {
        params.max_tokens = params.max_tokens.map(|limit| {
            limit
                .saturating_mul(REASONING_MAX_TOKENS_FACTOR)
                .max(MIN_REASONING_MAX_TOKENS)
        });
    }
    let user_msg = Message::user(ConversationId::new(), None, request.prompt.clone());
    let chat_req = ChatRequest::new(request.model_id.clone(), vec![user_msg], params)
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_local_runtime(request.local_runtime.0, request.local_runtime.1)
        .with_minimized_reasoning(minimize_reasoning);
    let sent_tokens = local_prompt_tokens(cfg.kind, &chat_req);
    let sent_at_least =
        sent_tokens.map(|tokens| tokens.saturating_sub(possible_overestimate(&request.prompt)));
    let mut parts = client
        .stream_chat(chat_req, cancel.clone())
        .await
        .map_err(CompletionError::from_provider)?;

    let mut output = CollectedOutput::default();
    let earlier_requests = reported.len();
    while let Some(part) = parts.next().await {
        if cancel.is_cancelled() {
            return Err(CompletionError::other("the request was cancelled"));
        }
        match part {
            Ok(StreamPart::Text(delta)) => output.text.push_str(&delta),
            Ok(StreamPart::Reasoning(delta)) => output.reasoning.push_str(&delta),
            Ok(StreamPart::Finish(reason)) => {
                // Also after some text: the fragment before a refusal is no answer.
                output.refused |= matches!(reason, FinishReason::ContentFilter(_));
                output.finish_reason = Some(reason);
            }
            Ok(StreamPart::Refusal(_)) => output.refused = true,
            Ok(StreamPart::TextWasReasoning) => {
                output.reasoning.push_str(&std::mem::take(&mut output.text));
            }
            // Usage parts are cumulative, so the last one of a request wins.
            Ok(StreamPart::Usage(usage)) => {
                reported.truncate(earlier_requests);
                reported.push(usage);
            }
            Ok(_) => {}
            Err(err) => {
                if output.error.is_none() {
                    output.error = Some(err);
                }
            }
        }
    }
    // The model stopped after its reasoning, so there is no answer.
    if output.text.trim_end().ends_with("</think>") {
        output.reasoning.push_str(&std::mem::take(&mut output.text));
    }
    // A summary of half a chat would replace all of it without a sign. It is dropped
    // only if even a low estimate shows that, because an outline takes its place.
    let usage = reported.get(earlier_requests).copied();
    let was_lost = |sent| state.prompt_was_lost(cfg, client, &request.model_id, sent, usage);
    if was_lost(sent_at_least).await {
        return Err(CompletionError::other(
            "the server read only part of the chat",
        ));
    }
    // Titles are made from too little text to get here.
    if was_lost(sent_tokens).await {
        state.notify(
            NotificationLevel::Warning,
            "Summary May Be Incomplete",
            format!(
                "The server may have read only part of the chat for {}. Check that the summary \
                 covers all of it.",
                request.model_id
            ),
        );
    }
    Ok(output)
}

/// Returns the visible answer, or as a last resort whatever follows `</think>` in the reasoning.
fn answer_without_thinking(output: &CollectedOutput) -> Option<String> {
    let text = output.text.trim();
    if !text.is_empty() {
        // Some chat templates open the thinking block themselves, so that only the closing tag
        // reaches the client and the thinking looks like text.
        return Some(text_after_thinking(text).unwrap_or(text).to_owned());
    }
    text_after_thinking(&output.reasoning).map(str::to_owned)
}

/// Returns what follows the tag that ends the thinking, or `None` when `text` has no such tag.
///
/// An answer may be about these tags, so a tag in quotes or backticks is not a boundary. Neither
/// is a closing tag whose opening tag comes later than the start of the text.
fn text_after_thinking(text: &str) -> Option<&str> {
    let text = text.trim();
    let (thinking, answer) = split_at_unquoted(text, "</think>")?;
    let opened_later =
        split_at_unquoted(thinking, "<think>").is_some_and(|(before, _)| !before.trim().is_empty());
    if opened_later {
        return None;
    }
    let answer = answer.trim();
    (!answer.is_empty()).then_some(answer)
}

/// Splits `text` at the first `tag` that has no quotation mark or backtick next to it.
fn split_at_unquoted<'a>(text: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    const QUOTES: [char; 7] = ['`', '"', '\'', '“', '”', '‘', '’'];
    text.match_indices(tag)
        .map(|(start, _)| (&text[..start], &text[start + tag.len()..]))
        .find(|(before, after)| !before.ends_with(QUOTES) && !after.starts_with(QUOTES))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(text: &str, reasoning: &str) -> Option<String> {
        answer_without_thinking(&CollectedOutput {
            text: text.to_owned(),
            reasoning: reasoning.to_owned(),
            ..CollectedOutput::default()
        })
    }

    #[test]
    fn answer_drops_thinking_before_the_closing_tag() {
        assert_eq!(
            answer(" B-tree splits\n", "hm").as_deref(),
            Some("B-tree splits")
        );
        assert_eq!(
            answer("The user asks...\n</think>\n\nB-tree splits", "").as_deref(),
            Some("B-tree splits")
        );
        assert_eq!(
            answer("", "The user asks...</think>B-tree splits").as_deref(),
            Some("B-tree splits")
        );
        assert_eq!(answer("", "The user asks..."), None);
        assert_eq!(
            answer("<think>The user asks...</think>B-tree splits", "").as_deref(),
            Some("B-tree splits")
        );
        assert_eq!(
            answer("It mentions `</think>`.\n</think>\nTag handling", "").as_deref(),
            Some("Tag handling")
        );
    }

    #[test]
    fn answer_that_mentions_the_thinking_tags_is_kept_whole() {
        for text in [
            "Split replies at `</think>` tags.",
            "Split replies at \"</think>\" tags.",
            "- Fix titles\n- Remove `<think>...</think>` from titles",
            "- Fix titles\n- Remove <think>...</think> from titles",
            "Example:\n```\n<think>plan</think>\nanswer\n```\nDone",
        ] {
            assert_eq!(answer(text, "").as_deref(), Some(text));
        }
    }

    #[test]
    fn detects_context_length_provider_errors() {
        for err in [
            ProviderError::Http {
                status: 400,
                message: "OpenAI: This model's maximum context length is 128000 tokens".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "Anthropic: prompt is too long: 210000 tokens > 200000 maximum".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "context_length_exceeded".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "Gemini: The input token count (2000000) exceeds the maximum number of tokens allowed".into(),
            },
            ProviderError::Http {
                status: 413,
                message: "Request too large".into(),
            },
            ProviderError::Http {
                status: 422,
                message: "prompt exceeds available context size".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "too many tokens".into(),
            },
            ProviderError::Http {
                status: 422,
                message: "token limit exceeded".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "request exceeds maximum token limit".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "input exceeds maximum allowed length".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "request exceeds model limit".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "payload too large".into(),
            },
            ProviderError::ContextLength {
                message: "OpenAI: This model's maximum context length is 128000 tokens".into(),
            },
            ProviderError::ContextLength {
                message: "Anthropic: Request exceeds the maximum size".into(),
            },
        ] {
            assert!(is_context_length_error(&err), "expected match for {err:?}");
        }

        for err in [
            ProviderError::Auth {
                message: "invalid key".into(),
            },
            ProviderError::Http {
                status: 500,
                message: "context length error".into(),
            },
            ProviderError::Http {
                status: 402,
                message: "Insufficient credits: token limit exceeded".into(),
            },
            ProviderError::Http {
                status: 400,
                message: "invalid model id".into(),
            },
            ProviderError::Http {
                status: 413,
                message: "image payload exceeds limit".into(),
            },
            ProviderError::ContextLength {
                message: "image payload exceeds limit".into(),
            },
            ProviderError::RateLimit {
                retry_after_secs: Some(5),
                message: "too many tokens per minute".into(),
            },
        ] {
            assert!(
                !is_context_length_error(&err),
                "unexpected match for {err:?}"
            );
        }

        for status in [400, 413, 422] {
            for message in [
                "too many tokens per minute",
                "token limit exceeded for quota",
                "exceeds maximum tokens per minute",
                "Request too large for gpt-4o in organization org-123 on tokens per min (TPM): Limit 30000, Requested 45000.",
                "request_too_large: tokens per min (TPM) exceeded",
                "payload too large for rate limit",
                "prompt exceeds rate limit of 30000 tokens per minute",
                "input token count exceeds rate limit of 30000 tokens per minute",
                "prompt token limit per minute exceeded",
                "prompt tokens limit exceeded per minute",
                "request exceeds model rate limit (TPM)",
                "input exceeds the rate limit of 30000 tokens per minute",
                "input exceeds quota",
                "Insufficient credits: too many tokens",
                "Your credit balance is too low: token limit exceeded",
                "Billing hard limit reached: token limit exceeded",
                "billing_not_active: request too large",
                "out of credits: prompt exceeds limit",
                "rate_limit_exceeded: token limit exceeded",
                "rate-limit exceeded: token limit exceeded",
                "RESOURCE_EXHAUSTED: token limit exceeded",
                "too many requests: token limit exceeded",
                "too many tokens per day",
            ] {
                let err = ProviderError::Http {
                    status,
                    message: message.into(),
                };
                assert!(
                    !is_context_length_error(&err),
                    "unexpected match for {err:?}"
                );
            }
        }
    }
}
