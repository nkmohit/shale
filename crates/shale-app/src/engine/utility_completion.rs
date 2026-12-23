//! Short background completions (titles and branch summaries) that also work on reasoning models.

use futures::StreamExt as _;
use shale_core::{ConversationId, Message, ModelParams};
use shale_providers::{ChatRequest, FinishReason, LlmProvider, PromptReuse, StreamPart};
use tokio_util::sync::CancellationToken;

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
}

#[derive(Default)]
struct CollectedOutput {
    text: String,
    reasoning: String,
    hit_token_limit: bool,
    error: Option<String>,
}

/// Runs `request` and returns the trimmed answer without any thinking.
///
/// When a model that was not known to reason spends the whole answer on thinking, the request is
/// repeated once with thinking minimized and a higher output limit.
///
/// # Errors
/// Returns a user-facing reason when there is no usable text.
pub(super) async fn run_utility_completion(
    client: &dyn LlmProvider,
    request: UtilityCompletion,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let mut minimize_reasoning = request.is_reasoning_model;
    loop {
        let output = collect_output(client, &request, minimize_reasoning, cancel).await?;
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
    client: &dyn LlmProvider,
    request: &UtilityCompletion,
    minimize_reasoning: bool,
    cancel: &CancellationToken,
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
        .with_minimized_reasoning(minimize_reasoning);
    let mut parts = client
        .stream_chat(chat_req, cancel.clone())
        .await
        .map_err(|err| err.to_string())?;

    let mut output = CollectedOutput::default();
    while let Some(part) = parts.next().await {
        if cancel.is_cancelled() {
            return Err("the request was cancelled".to_owned());
        }
        match part {
            Ok(StreamPart::Text(delta)) => output.text.push_str(&delta),
            Ok(StreamPart::Reasoning(delta)) => output.reasoning.push_str(&delta),
            Ok(StreamPart::Finish(reason)) => {
                output.hit_token_limit = reason == FinishReason::Length;
            }
            Ok(_) => {}
            Err(err) => output.error = Some(err.to_string()),
        }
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

fn text_after_thinking(text: &str) -> Option<&str> {
    let (thinking, answer) = text.split_once("</think>")?;
    // A summary may quote the tag, for example as `</think>`. That is not the end of thinking.
    if thinking.ends_with('`') {
        return None;
    }
    let answer = answer.trim();
    (!answer.is_empty()).then_some(answer)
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
        let quoted = "Split replies at `</think>` tags.";
        assert_eq!(answer(quoted, "").as_deref(), Some(quoted));
    }
}
