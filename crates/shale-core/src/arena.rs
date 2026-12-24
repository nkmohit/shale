//! Multi-model side-by-side arena comparison models.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::events::KnowledgeCitation;
use crate::ids::{ArenaSessionId, ConversationId, MessageId};
use crate::outside_text::TextOrigin;
use crate::provider::{ModelParams, ProviderKind, ResponseLatency, TokenUsage};
use crate::tree::{Message, MessageStatus};

/// Maximum number of concurrent model columns in an arena comparison.
pub const MAX_ARENA_COLUMNS: usize = 4;

/// Existing conversation that an [`ArenaSession`] continues.
///
/// The user turn's message ID is reserved when the run starts, so adding the answers to the
/// conversation tree is idempotent: anything already present in the tree is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArenaContext {
    pub conversation_id: ConversationId,
    /// Message the prompt follows. Every column receives the path from the root to it.
    pub leaf_id: MessageId,
    /// ID the prompt gets once it is added to the conversation as a user turn.
    pub user_message_id: MessageId,
    /// Whether enabled local knowledge folders are searched for each column, as in chat.
    #[serde(default)]
    pub use_knowledge: bool,
}

/// Usage billed for an earlier attempt of a column that was retried.
///
/// Kept apart from the column's current usage so that a retry never drops spend from analytics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaAttemptUsage {
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// When the attempt started, or `None` if it started with the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
}

/// A single model response column inside an [`ArenaSession`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaColumn {
    pub model_id: String,
    pub provider_kind: ProviderKind,
    pub params: ModelParams,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    pub status: MessageStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<ResponseLatency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// ID this answer gets once it is added to the conversation in [`ArenaSession::context`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    /// Billed usage of earlier attempts that were replaced by a retry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prior_attempts: Vec<ArenaAttemptUsage>,
    /// When the current attempt started, or `None` if it started with the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Sources of the answer, as in [`Message::citations`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<KnowledgeCitation>,
}

impl ArenaColumn {
    /// Creates a new pending arena column for the given model target.
    #[must_use]
    pub fn new(
        provider_kind: ProviderKind,
        model_id: impl Into<String>,
        params: ModelParams,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            provider_kind,
            params,
            content: String::new(),
            reasoning: None,
            status: MessageStatus::Pending,
            usage: None,
            latency: None,
            cost_usd: None,
            message_id: None,
            prior_attempts: Vec::new(),
            started_at: None,
            citations: Vec::new(),
        }
    }

    /// Returns `true` once the column holds a finished, non-empty answer.
    #[must_use]
    pub fn has_answer(&self) -> bool {
        matches!(
            self.status,
            MessageStatus::Complete | MessageStatus::EndedEarly(_)
        ) && !self.content.trim().is_empty()
    }
}

/// Side-by-side evaluation session comparing up to [`MAX_ARENA_COLUMNS`] models on one prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaSession {
    pub id: ArenaSessionId,
    pub prompt: String,
    pub columns: Vec<ArenaColumn>,
    pub winner: Option<usize>,
    pub created_at: DateTime<Utc>,
    /// Conversation this run continues, or `None` for a standalone prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ArenaContext>,
}

impl ArenaSession {
    /// Creates a validated arena session with `1..=MAX_ARENA_COLUMNS` columns.
    pub fn new(prompt: impl Into<String>, columns: Vec<ArenaColumn>) -> CoreResult<Self> {
        if columns.is_empty() || columns.len() > MAX_ARENA_COLUMNS {
            return Err(CoreError::InvalidArenaConfig(format!(
                "arena requires between 1 and {MAX_ARENA_COLUMNS} columns, got {}",
                columns.len()
            )));
        }
        Ok(Self {
            id: ArenaSessionId::new(),
            prompt: prompt.into(),
            columns,
            winner: None,
            created_at: Utc::now(),
            context: None,
        })
    }

    /// Makes this session continue the conversation in `context` and reserves a message ID for
    /// every column's answer.
    #[must_use]
    pub fn with_context(mut self, context: ArenaContext) -> Self {
        self.context = Some(context);
        for col in &mut self.columns {
            col.message_id = Some(MessageId::new());
        }
        self
    }

    /// Clears `column_index` so it can run again on the given model, leaving every other column
    /// untouched. Usage already billed for the column moves to [`ArenaColumn::prior_attempts`].
    pub fn restart_column(
        &mut self,
        column_index: usize,
        provider_kind: ProviderKind,
        model_id: impl Into<String>,
        params: ModelParams,
    ) -> CoreResult<()> {
        let len = self.columns.len();
        let col = self.columns.get_mut(column_index).ok_or_else(|| {
            CoreError::InvalidArenaConfig(format!(
                "column index {column_index} out of bounds for {len} columns"
            ))
        })?;
        let mut fresh = ArenaColumn::new(provider_kind, model_id, params);
        // An answer that is already in the conversation stays there, so the new attempt needs an
        // ID of its own.
        fresh.message_id = self.context.map(|_| MessageId::new());
        fresh.started_at = Some(Utc::now());
        fresh.prior_attempts = std::mem::take(&mut col.prior_attempts);
        if let Some(usage) = col.usage {
            fresh.prior_attempts.push(ArenaAttemptUsage {
                provider_kind: col.provider_kind,
                model_id: std::mem::take(&mut col.model_id),
                usage,
                cost_usd: col.cost_usd,
                started_at: col.started_at,
            });
        }
        *col = fresh;
        if self.winner == Some(column_index) {
            self.winner = None;
        }
        Ok(())
    }

    /// Builds the conversation messages for this run that `already_present` does not report as
    /// part of the tree: the user turn once, then one assistant sibling per completed column.
    ///
    /// `base` is the creation time of the first one, see
    /// [`ConversationTree::next_message_time`](crate::ConversationTree::next_message_time).
    /// Returns nothing for a session without [`Self::context`].
    #[must_use]
    pub fn branch_messages(
        &self,
        base: DateTime<Utc>,
        already_present: impl Fn(MessageId) -> bool,
    ) -> Vec<Message> {
        let Some(context) = self.context else {
            return Vec::new();
        };
        // Siblings are ordered by creation time, so distinct timestamps keep the column order.
        let mut messages = Vec::with_capacity(self.columns.len() + 1);
        if !already_present(context.user_message_id) {
            let mut user = Message::user(
                context.conversation_id,
                Some(context.leaf_id),
                self.prompt.clone(),
            );
            user.id = context.user_message_id;
            user.created_at = base;
            messages.push(user);
        }
        for (offset, col) in (1_i64..).zip(&self.columns) {
            let Some(message_id) = col.message_id.filter(|&id| !already_present(id)) else {
                continue;
            };
            if !col.has_answer() {
                continue;
            }
            let mut answer = Message::assistant(
                context.conversation_id,
                Some(context.user_message_id),
                col.provider_kind,
                col.model_id.clone(),
                col.content.clone(),
                col.status.clone(),
            );
            answer.id = message_id;
            answer.reasoning = col.reasoning.clone();
            answer.usage = col.usage;
            answer.latency = col.latency;
            answer.citations = col.citations.clone();
            // Only Local Knowledge adds sources in the Arena.
            if !answer.citations.is_empty() {
                answer.add_outside_origin(TextOrigin::Knowledge);
            }
            answer.created_at = base + Duration::microseconds(offset);
            messages.push(answer);
        }
        messages
    }

    /// Appends streamed text and optional reasoning text to `column_index`.
    pub fn append_delta(
        &mut self,
        column_index: usize,
        text_delta: &str,
        reasoning_delta: Option<&str>,
    ) -> CoreResult<()> {
        let len = self.columns.len();
        let col = self.columns.get_mut(column_index).ok_or_else(|| {
            CoreError::InvalidArenaConfig(format!(
                "column index {column_index} out of bounds for {len} columns"
            ))
        })?;
        if matches!(col.status, MessageStatus::Pending) {
            col.status = MessageStatus::Streaming;
        }
        if !text_delta.is_empty() {
            col.content.push_str(text_delta);
        }
        if let Some(reasoning) = reasoning_delta
            && !reasoning.is_empty()
        {
            col.reasoning
                .get_or_insert_with(String::new)
                .push_str(reasoning);
        }
        Ok(())
    }

    /// Moves the text of `column_index` to its reasoning, after a closing tag
    /// showed what it was.
    pub fn move_text_to_reasoning(&mut self, column_index: usize) {
        if let Some(col) = self.columns.get_mut(column_index) {
            crate::tree::move_text_to_reasoning(&mut col.content, &mut col.reasoning, 0);
        }
    }

    /// Marks `column_index` as the user-selected winner of this comparison.
    pub fn pick_winner(&mut self, column_index: usize) -> CoreResult<()> {
        if column_index >= self.columns.len() {
            return Err(CoreError::InvalidArenaConfig(format!(
                "winner index {column_index} out of bounds for {} columns",
                self.columns.len()
            )));
        }
        self.winner = Some(column_index);
        Ok(())
    }

    /// Returns the winning column, if one has been picked.
    #[must_use]
    pub fn winning_column(&self) -> Option<&ArenaColumn> {
        self.winner.and_then(|idx| self.columns.get(idx))
    }

    /// Marks columns that were still pending or streaming as cancelled.
    ///
    /// A run cut short by a crash or forced quit is persisted mid-stream. No task will ever finish
    /// those columns, so a reopened session must not present them as live.
    pub fn cancel_interrupted_columns(&mut self) {
        for col in &mut self.columns {
            if col.status.is_in_progress() {
                col.status = MessageStatus::Cancelled;
            }
        }
    }

    /// Total estimated USD cost across all columns in the session, including retried attempts.
    #[must_use]
    pub fn total_cost_usd(&self) -> f64 {
        self.columns
            .iter()
            .flat_map(|c| {
                c.prior_attempts
                    .iter()
                    .map(|attempt| attempt.cost_usd)
                    .chain([c.cost_usd])
            })
            .flatten()
            .sum()
    }
}

/// Longest prompt excerpt, in characters, carried by an [`ArenaSessionSummary`].
const ARENA_PROMPT_PREVIEW_CHARS: usize = 160;

/// Lightweight row describing one persisted [`ArenaSession`] in the Arena history list.
///
/// Response text stays in the store until the session is reopened, so listing many runs does not
/// copy every column's output into the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArenaSessionSummary {
    pub id: ArenaSessionId,
    /// First non-empty prompt line, shortened for display.
    pub prompt_preview: String,
    /// Model identifiers in column order.
    pub model_ids: Vec<String>,
    /// Index into `model_ids` of the picked winner, if any.
    pub winner: Option<usize>,
    pub created_at: DateTime<Utc>,
    /// Whether the engine is still streaming this session. A running session can be neither
    /// reopened nor deleted.
    pub is_running: bool,
}

impl ArenaSessionSummary {
    /// Summarizes `session`. `is_running` comes from the engine because a persisted column can
    /// still read as streaming after a crash.
    #[must_use]
    pub fn new(session: &ArenaSession, is_running: bool) -> Self {
        let first_line = session
            .prompt
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default();
        let mut prompt_preview: String = first_line
            .chars()
            .take(ARENA_PROMPT_PREVIEW_CHARS)
            .collect();
        if prompt_preview.len() < first_line.len() {
            prompt_preview.push('…');
        }
        Self {
            id: session.id,
            prompt_preview,
            model_ids: session.columns.iter().map(|c| c.model_id.clone()).collect(),
            winner: session.winner.filter(|&idx| idx < session.columns.len()),
            created_at: session.created_at,
            is_running,
        }
    }

    /// Returns the picked winner's model identifier, if any.
    #[must_use]
    pub fn winner_model_id(&self) -> Option<&str> {
        self.winner
            .and_then(|idx| self.model_ids.get(idx))
            .map(String::as_str)
    }
}
