//! Multi-model side-by-side arena comparison models.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::ids::ArenaSessionId;
use crate::provider::{ModelParams, ProviderKind, ResponseLatency, TokenUsage};
use crate::rating::ReplyRating;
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
    /// The user's ratings by column index. Independent of `winner`: picking a winner
    /// rates nothing, and a rating picks no winner.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ratings: BTreeMap<usize, ReplyRating>,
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
            ratings: BTreeMap::new(),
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

    /// Sets the rating of `column_index`, or takes it back with `None`.
    pub fn set_rating(&mut self, column_index: usize, rating: Option<ReplyRating>) {
        match rating {
            Some(rating) if column_index < self.columns.len() => {
                self.ratings.insert(column_index, rating);
            }
            _ => {
                self.ratings.remove(&column_index);
            }
        }
    }

    /// Returns the winning column, if one has been picked.
    #[must_use]
    pub fn winning_column(&self) -> Option<&ArenaColumn> {
        self.winner.and_then(|idx| self.columns.get(idx))
    }

    /// Total estimated USD cost across all columns in the session.
    #[must_use]
    pub fn total_cost_usd(&self) -> f64 {
        self.columns.iter().filter_map(|c| c.cost_usd).sum()
    }
}
