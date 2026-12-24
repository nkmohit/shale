//! Short background completions (titles and branch summaries) that also work on reasoning models.

use std::sync::Arc;

use futures::StreamExt as _;
use shale_core::{
    ConversationId, KeepLoaded, Message, ModelParams, NotificationLevel, ProviderConfig, TokenUsage,
};
use shale_providers::{ChatRequest, FinishReason, LlmProvider, PromptReuse, StreamPart};
use tokio_util::sync::CancellationToken;

use super::EngineState;
use super::local_runtime::{local_prompt_tokens, possible_overestimate};

/// Smallest output limit for a model that may think first. Local runtimes count thinking toward
/// `max_tokens`, so the 24 tokens a title needs would be spent before the title starts.
const MIN_REASONING_MAX_TOKENS: u32 = 512;

/// How much larger the output limit is for a model that may think first.
const REASONING_MAX_TOKENS_FACTOR: u32 = 4;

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
    hit_token_limit: bool,
    refused: bool,
    error: Option<String>,
}

/// Runs `request` and returns the trimmed answer without any thinking.
///
/// When a model that was not known to reason spends the whole answer on thinking, the request is
/// repeated once with thinking minimized and a higher output limit. The usage of each request is
/// added to `reported`, also when it fails or this future is dropped.
///
/// # Errors
/// Returns a user-facing reason when there is no usable text.
pub(super) async fn run_utility_completion(
    state: &Arc<EngineState>,
    cfg: &ProviderConfig,
    client: &dyn LlmProvider,
    request: UtilityCompletion,
    cancel: &CancellationToken,
    reported: &mut Vec<TokenUsage>,
) -> Result<String, String> {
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
            return Err("the model refused to answer".to_owned());
        }
        if let Some(answer) = answer_without_thinking(&output) {
            return Ok(answer);
        }
        if let Some(error) = output.error {
            return Err(error);
        }
        // Some providers hide thinking, so an empty answer that hit the limit counts as well.
        let only_thought = !output.reasoning.trim().is_empty() || output.hit_token_limit;
        if !only_thought {
            return Err("the model returned an empty answer".to_owned());
        }
        if minimize_reasoning {
            return Err("the model only returned its thinking, not an answer".to_owned());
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
) -> Result<CollectedOutput, String> {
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
        .map_err(|err| err.to_string())?;

    let mut output = CollectedOutput::default();
    let earlier_requests = reported.len();
    while let Some(part) = parts.next().await {
        if cancel.is_cancelled() {
            return Err("the request was cancelled".to_owned());
        }
        match part {
            Ok(StreamPart::Text(delta)) => output.text.push_str(&delta),
            Ok(StreamPart::Reasoning(delta)) => output.reasoning.push_str(&delta),
            Ok(StreamPart::Finish(reason)) => {
                output.hit_token_limit =
                    matches!(reason, FinishReason::Length | FinishReason::ContextWindow);
                // Also after some text: the fragment before a refusal is no answer.
                output.refused |= matches!(reason, FinishReason::ContentFilter(_));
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
            Err(err) => output.error = Some(err.to_string()),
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
        return Err("the server read only part of the chat".to_owned());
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
}
