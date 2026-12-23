//! Multi-model side-by-side arena comparison models.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::ids::ArenaSessionId;
use crate::provider::{ModelParams, ProviderKind, ResponseLatency, TokenUsage};
use crate::tree::MessageStatus;

/// Maximum number of concurrent model columns in an arena comparison.
pub const MAX_ARENA_COLUMNS: usize = 4;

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
        }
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
        })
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

    /// Total estimated USD cost across all columns in the session.
    #[must_use]
    pub fn total_cost_usd(&self) -> f64 {
        self.columns.iter().filter_map(|c| c.cost_usd).sum()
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
