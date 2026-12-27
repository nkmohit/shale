//! One message with its role, status and usage.

use std::borrow::Cow;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::events::KnowledgeCitation;
use crate::ids::{ConversationId, MessageId};
use crate::mcp::ToolCallRecord;
use crate::outside_text::TextOrigin;
use crate::provider::{
    ProviderKind, ResponseLatency, TokenUsage, is_quota_message_lower, is_rate_limit_message_lower,
};
use crate::reply_pricing::{ReplyPricing, reply_cost_usd};

use super::attachment::{Attachment, count_images};
use super::find::snippet_preview;

/// Author role of a message in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => f.write_str("system"),
            Self::User => f.write_str("user"),
            Self::Assistant => f.write_str("assistant"),
            Self::Tool => f.write_str("tool"),
        }
    }
}

/// Lifecycle state of a message node.
///
/// Adjacently tagged so [`MessageStatus::Error`] can be stored. An internally
/// tagged enum cannot serialize a newtype variant that contains a string
/// (`cannot serialize tagged newtype variant`). Unit variants stay
/// `{"status":"<name>"}`, which is the shape already written for pending,
/// streaming, complete, and cancelled rows, so those rows load without a
/// migration. `Error` is `{"status":"error","message":"<text>"}` and
/// `EndedEarly` is `{"status":"ended_early","message":{"reason":"<name>",...}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "message", rename_all = "snake_case")]
pub enum MessageStatus {
    Pending,
    Streaming,
    Complete,
    /// Stopped by the user, or interrupted by an app exit.
    Cancelled,
    /// The provider ended the reply before the model was done. The text so far
    /// is valid but incomplete, and may be empty.
    EndedEarly(StopReason),
    Error(String),
}

/// Why a provider ended a reply before the model was done.
///
/// Tagged by name inside an object, so each reason can carry its own details
/// without changing the stored form of the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum StopReason {
    /// The reply reached the maximum number of output tokens.
    OutputLimit,
    /// The conversation filled the model's context window. A continuation would be
    /// longer still, so it cannot help.
    ContextWindow,
    /// The tool-calling loop hit the configured round cap before finishing.
    ToolRoundLimit {
        /// Round budget in effect when the turn paused.
        limit: u32,
        /// Number of requested tool calls on the final round that were not executed.
        #[serde(default)]
        skipped_calls: u32,
    },
    /// A safety filter blocked the reply, or the model refused to go on.
    ContentFilter {
        /// The provider's own wording, such as `SAFETY` or `refusal`.
        provider_reason: String,
    },
    /// Any other reason that is not a natural end of the reply.
    Other {
        /// The provider's own wording, such as `LANGUAGE`.
        provider_reason: String,
    },
}

/// Classified category for a failed assistant response or stream.
///
/// Persisted alongside [`MessageStatus::Error`] (and carried on
/// [`CoreEvent::StreamError`](crate::events::CoreEvent::StreamError),
/// [`CoreEvent::QuickAskError`](crate::events::CoreEvent::QuickAskError),
/// [`CoreEvent::ArenaColumnFinished`](crate::events::CoreEvent::ArenaColumnFinished),
/// and [`ArenaColumn::error_kind`](crate::ArenaColumn::error_kind)) so recovery UI
/// survives restarts without reparsing raw upstream strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamErrorKind {
    /// Missing or rejected API credentials.
    Auth {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<ProviderKind>,
        /// `true` when no key is configured rather than an existing key being rejected.
        #[serde(default)]
        missing_key: bool,
    },
    /// Rate limit or quota exhausted (HTTP 429 or equivalent).
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    /// Request exceeded the model's context window or payload limit.
    ContextTooLong,
    /// Requested model was not found or is unavailable on the provider.
    ModelNotFound,
    /// Provider endpoint could not be reached (DNS, connect refused, TLS, timeout).
    Unreachable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default)]
        is_local: bool,
    },
    /// Provider rejected the request due to safety or content policy filters.
    ContentFilter,
    /// Provider is temporarily overloaded or hit a transient server error.
    Overloaded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    /// Provider rejected the request or terminated with a protocol error.
    ProviderRejected,
    /// Stream dropped before the provider signalled completion.
    Interrupted,
    /// Unclassified failure.
    Other,
}

impl StreamErrorKind {
    /// Returns `true` when this error indicates a missing API key rather than a rejected one.
    #[must_use]
    pub const fn is_missing_key(&self) -> bool {
        matches!(
            self,
            Self::Auth {
                missing_key: true,
                ..
            }
        )
    }

    /// Best-effort classification for legacy untagged error messages stored without `error_kind`.
    #[must_use]
    pub fn classify_legacy_message(message: &str, provider: Option<ProviderKind>) -> Self {
        if message.contains("API key is not configured") {
            return Self::Auth {
                provider,
                missing_key: true,
            };
        }
        let lower = message.to_ascii_lowercase();
        if lower.contains("authentication failed")
            || lower.contains("api key not valid")
            || lower.contains("api_key_invalid")
            || lower.contains("incorrect api key")
            || lower.contains("invalid api key")
            || lower.contains("invalid x-api-key")
            || lower.contains("http 401")
            || lower.contains("http 403")
        {
            return Self::Auth {
                provider,
                missing_key: false,
            };
        }
        let is_quota = is_quota_message_lower(&lower);
        let rate_or_quota = is_quota
            || is_rate_limit_message_lower(&lower)
            || lower.contains("http 429")
            || lower.contains("http 402");
        if is_quota || lower.contains("http 429") || lower.contains("http 402") {
            return Self::RateLimited {
                retry_after_secs: extract_retry_after_secs(&lower),
            };
        }
        if lower.contains("context_length_exceeded")
            || lower.contains("maximum context length")
            || lower.contains("prompt is too long")
            || lower.contains("exceeds the context length")
            || lower.contains("longer than the context length")
            || lower.contains("exceeds the available context")
            || (!rate_or_quota
                && ((lower.contains("input token count") && lower.contains("exceeds"))
                    || lower.contains("http 413")))
        {
            return Self::ContextTooLong;
        }
        if rate_or_quota {
            return Self::RateLimited {
                retry_after_secs: extract_retry_after_secs(&lower),
            };
        }
        if lower.contains("connection refused")
            || lower.contains("no response headers within")
            || lower.contains("request timed out")
            || lower.contains("timed out")
            || lower.contains("dns error")
            || lower.contains("network error:")
        {
            let is_local = provider.is_some_and(|p| p.is_local());
            return Self::Unreachable {
                base_url: None,
                is_local,
            };
        }
        if lower.contains("model_not_found")
            || lower.contains("not_found_error")
            || lower.contains("model not found")
            || lower.contains("http 404")
        {
            return Self::ModelNotFound;
        }
        if lower.contains("content_policy_violation")
            || lower.contains("content filter")
            || lower.contains("safety filter")
            || lower.contains("prohibited_content")
        {
            return Self::ContentFilter;
        }
        if lower.contains("overloaded")
            || lower.contains("http 500")
            || lower.contains("http 502")
            || lower.contains("http 503")
            || lower.contains("http 504")
            || lower.contains("http 529")
        {
            return Self::Overloaded {
                retry_after_secs: extract_retry_after_secs(&lower),
            };
        }
        if lower.contains("response truncated")
            || lower.contains("stream ended before")
            || lower.contains("connection dropped")
        {
            return Self::Interrupted;
        }
        if lower.contains("protocol error") || lower.contains("error finish_reason") {
            return Self::ProviderRejected;
        }
        Self::Other
    }
}

fn extract_retry_after_secs(lower: &str) -> Option<u64> {
    let idx = lower.find("retry after ")?;
    let tail = &lower[idx + "retry after ".len()..];
    let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok().filter(|&s| s > 0)
}

impl StopReason {
    /// Short sentence shown under the reply and in exports.
    #[must_use]
    pub fn notice(&self) -> Cow<'static, str> {
        match self {
            Self::OutputLimit => "Stopped: output limit reached".into(),
            Self::ContextWindow => "Stopped: the model's context window is full".into(),
            Self::ToolRoundLimit {
                limit,
                skipped_calls,
            } => match *skipped_calls {
                0 => format!("Stopped: tool round limit reached ({limit})").into(),
                1 => format!(
                    "Stopped: tool round limit reached ({limit}); 1 tool call was not executed"
                )
                .into(),
                count => format!(
                    "Stopped: tool round limit reached ({limit}); {count} tool calls were not executed"
                )
                .into(),
            },
            Self::ContentFilter { provider_reason } => {
                format!("Stopped by the provider's safety filter ({provider_reason})").into()
            }
            Self::Other { provider_reason } => {
                format!("Stopped early by the provider ({provider_reason})").into()
            }
        }
    }

    /// Returns `true` if asking the model for more text can finish the reply.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        match self {
            Self::OutputLimit | Self::ToolRoundLimit { .. } => true,
            Self::ContextWindow | Self::ContentFilter { .. } | Self::Other { .. } => false,
        }
    }
}

impl MessageStatus {
    /// Returns `true` if the message is still actively generating.
    #[must_use]
    pub const fn is_in_progress(&self) -> bool {
        matches!(self, Self::Pending | Self::Streaming)
    }

    /// Returns `true` if **Continue** may extend a reply in this state.
    #[must_use]
    pub const fn can_continue(&self) -> bool {
        match self {
            Self::Cancelled => true,
            Self::EndedEarly(reason) => reason.can_continue(),
            Self::Pending | Self::Streaming | Self::Complete | Self::Error(_) => false,
        }
    }
}

/// A single message node within a [`ConversationTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub parent_id: Option<MessageId>,
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Opaque fingerprint of the provider card and endpoint that wrote
    /// [`reasoning`](Self::reasoning) and the reasoning in
    /// [`ToolCallRecord::provider_state`]. Every provider sends stored reasoning
    /// only to the same origin. `None` means unknown (older or imported
    /// messages), and such reasoning is never sent.
    ///
    /// Never part of an exported or imported file: the value could reveal the
    /// endpoint, and a file must not choose where reasoning goes. SQLite stores it
    /// in its own column.
    #[serde(skip)]
    pub reasoning_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderKind>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCallRecord>,
    /// Local Knowledge passages in the prompt of this reply, and web pages found for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<KnowledgeCitation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<ResponseLatency>,
    /// Price decided when the request was sent. `None` means that the usual price of the
    /// model applies, as for hosted providers other than OpenRouter and for replies of
    /// older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ReplyPricing>,
    pub created_at: DateTime<Utc>,
    pub status: MessageStatus,
    /// Structured error category persisted alongside [`MessageStatus::Error`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<StreamErrorKind>,
    /// Primary model ID when this reply was answered by a fallback model instead.
    /// `None` when the requested model answered directly or for messages saved before
    /// fallback metadata existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_from_model: Option<String>,
    /// Origins of text from outside that this message was written from and that
    /// nothing else in it shows: knowledge passages and web results of the provider's
    /// own search for a reply, and everything that a summary covers. `None` for
    /// messages saved before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_origins: Option<Vec<TextOrigin>>,
}

/// Moves `content` from byte `from` to the end of `reasoning`.
///
/// A model that streams `reasoning…</think>answer` without an opening tag shows
/// only at the closing tag that its text so far was reasoning. As in a complete
/// `<think>` block, line breaks before the reasoning are dropped, and blank
/// reasoning is dropped entirely. Does nothing if `from` is not a character
/// boundary inside `content`.
pub fn move_text_to_reasoning(content: &mut String, reasoning: &mut Option<String>, from: usize) {
    if !content.is_char_boundary(from) {
        return;
    }
    // Taking the whole buffer avoids copying a long text.
    let mut moved = if from == 0 {
        std::mem::take(content)
    } else {
        let tail = content[from..].to_owned();
        content.truncate(from);
        tail
    };
    if moved.trim().is_empty() {
        return;
    }
    let line_breaks = moved.len() - moved.trim_start_matches(['\n', '\r']).len();
    moved.drain(..line_breaks);
    match reasoning {
        Some(reasoning) => reasoning.push_str(&moved),
        None => *reasoning = Some(moved),
    }
}

impl Message {
    /// Whether the message was imported or belongs to an imported chat. Copies in a
    /// fork, an export, or another import count too.
    #[must_use]
    pub fn is_imported(&self) -> bool {
        self.id.is_foreign() || self.conversation_id.is_foreign()
    }

    /// Records that this message was written from text of `origin`. Returns whether
    /// that was not known yet.
    pub fn add_outside_origin(&mut self, origin: TextOrigin) -> bool {
        let origins = self.outside_origins.get_or_insert_default();
        let is_new = !origins.contains(&origin);
        if is_new {
            origins.push(origin);
        }
        is_new
    }

    /// Creates a completed user message.
    #[must_use]
    pub fn user(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::User,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    }

    /// Creates an assistant message (typically starting as [`MessageStatus::Pending`] or [`MessageStatus::Streaming`]).
    #[must_use]
    pub fn assistant(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        provider_id: ProviderKind,
        model_id: impl Into<String>,
        content: impl Into<String>,
        status: MessageStatus,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Assistant,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: Some(model_id.into()),
            provider_id: Some(provider_id),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    }

    /// Creates a system prompt message.
    #[must_use]
    pub fn system(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::System,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    }

    /// Creates a tool result message.
    #[must_use]
    pub fn tool(
        conversation_id: ConversationId,
        parent_id: Option<MessageId>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: MessageId::new(),
            conversation_id,
            parent_id,
            role: Role::Tool,
            content: content.into(),
            reasoning: None,
            reasoning_origin: None,
            model_id: None,
            provider_id: None,
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: Utc::now(),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        }
    }

    /// First non-empty line of the content, cut to `max_chars` characters.
    #[must_use]
    pub fn preview_line(&self, max_chars: usize) -> String {
        snippet_preview(&self.content, max_chars)
    }

    /// Estimates the USD cost for this message using its own recorded
    /// `provider_id`, `model_id`, `usage` and `pricing`. The usage sums every request of a
    /// tool-calling turn. Without a recorded price, the rates in effect when it was created
    /// apply.
    ///
    /// `created_at` can lie in the future: after a clock jump,
    /// [`ConversationTree::insert_new_message`] stamps messages later than the latest one
    /// in the conversation. Such a message gets today's rates, not announced later ones.
    ///
    /// Generated images are priced per image where the model is sold that way.
    /// Returns `None` when token usage, provider/model metadata, or model
    /// pricing is unavailable.
    #[must_use]
    pub fn estimated_cost_usd(&self) -> Option<f64> {
        let usage = self.usage.as_ref()?;
        if let Some(cost) = usage.billed_cost_usd() {
            return Some(cost);
        }
        let provider = self.provider_id?;
        let model_id = self.model_id.as_deref()?;
        let images = self.generated_image_count();
        let priced_at = self.created_at.min(Utc::now());
        if self.pricing.is_none() && images > 0 {
            return crate::provider::estimate_cost_with_images_at(
                provider, model_id, usage, images, priced_at,
            );
        }
        let last_tool_round = self
            .tool_calls
            .iter()
            .map(|call| call.round_index.unwrap_or(0))
            .max();
        let answered = matches!(
            &self.status,
            MessageStatus::Complete
                | MessageStatus::EndedEarly(
                    StopReason::OutputLimit
                        | StopReason::ContextWindow
                        | StopReason::ContentFilter { .. }
                        | StopReason::Other { .. }
                )
        );
        let requests = turn_request_count(last_tool_round, answered);
        reply_cost_usd(self.pricing, provider, model_id, usage, requests, priced_at)
    }

    /// Number of images the model generated in this message.
    ///
    /// Images on user messages are vision inputs and are not counted.
    #[must_use]
    pub fn generated_image_count(&self) -> u64 {
        if self.role != Role::Assistant {
            return 0;
        }
        count_images(&self.attachments)
    }
}

/// Number of model requests whose usage is summed on an assistant message.
///
/// `last_tool_round` is the highest zero-based tool round on the message, if it called
/// tools. An answered turn, also one that the provider ended early, made one more request,
/// for the answer after the last tool results. A cancelled or failed turn did not, or
/// stopped before that request reported its usage.
#[must_use]
pub fn turn_request_count(last_tool_round: Option<u32>, answered: bool) -> u64 {
    match last_tool_round {
        Some(round) => u64::from(round) + 1 + u64::from(answered),
        None => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_legacy_message_prefers_rate_limit_and_quota_over_ambiguous_context_signals() {
        for msg in [
            "Gateway: rate limit exceeded (HTTP 413)",
            "Gateway: too many tokens per minute (HTTP 413)",
            "Gateway: Request too large for gpt-4o in organization org-123 on tokens per min (TPM): Limit 30000, Requested 45000. (HTTP 413)",
            "Gateway: Input token count (50000) exceeds rate limit of 30000 tokens per minute (HTTP 400)",
            "OpenRouter: Insufficient credits: token limit exceeded (HTTP 402)",
            "Gateway: Insufficient credits (HTTP 413)",
            "Gateway: Your credit balance is too low: token limit exceeded (HTTP 400)",
            "Gateway: Billing hard limit reached: token limit exceeded (HTTP 400)",
            "Gateway: rate_limit_exceeded: token limit exceeded (HTTP 400)",
            "Gateway: rate-limit exceeded: token limit exceeded (HTTP 400)",
            "Gateway: RESOURCE_EXHAUSTED: token limit exceeded (HTTP 400)",
            "Gateway: too many requests: token limit exceeded (HTTP 400)",
            "Gateway: too many tokens per day (HTTP 400)",
            "Gateway: token limit exceeded for quota (HTTP 413)",
        ] {
            assert_eq!(
                StreamErrorKind::classify_legacy_message(msg, None),
                StreamErrorKind::RateLimited {
                    retry_after_secs: None,
                },
                "expected RateLimited for: {msg}"
            );
        }

        assert_eq!(
            StreamErrorKind::classify_legacy_message(
                "Gateway: too many tokens per minute (HTTP 413) (retry after 30s)",
                None,
            ),
            StreamErrorKind::RateLimited {
                retry_after_secs: Some(30),
            }
        );

        for msg in [
            "OpenAI: This model's maximum context length is 128000 tokens.",
            "Anthropic: prompt is too long: 210345 tokens > 200000 maximum",
            "Google Gemini: The input token count (2000000) exceeds the maximum number of tokens allowed (1048576). (HTTP 400)",
            "Anthropic: Request exceeds the maximum size (HTTP 413)",
            "Ollama: request (9000 tokens) exceeds the available context size (4096 tokens)",
            "OpenAI: context_length_exceeded",
        ] {
            assert_eq!(
                StreamErrorKind::classify_legacy_message(msg, None),
                StreamErrorKind::ContextTooLong,
                "expected ContextTooLong for: {msg}"
            );
        }
    }
}
