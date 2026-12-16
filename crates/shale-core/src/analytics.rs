//! Full-text search hit and cost analytics models.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{ConversationId, MessageId};
use crate::provider::{ProviderKind, TokenUsage};
use crate::tree::Role;

/// Single full-text search result matching a message in SQLite FTS5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub conversation_id: ConversationId,
    pub conversation_title: String,
    pub message_id: MessageId,
    pub snippet: String,
    pub role: Role,
    pub created_at: DateTime<Utc>,
}

/// Time window for filtering usage and cost analytics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostPeriod {
    /// Rolling last 7 days (`now - 7 days`).
    Last7Days,
    /// Rolling last 30 days (`now - 30 days`).
    #[default]
    Last30Days,
    /// All recorded messages with no date cutoff.
    AllTime,
}

impl CostPeriod {
    /// Computes the inclusive UTC lower bound (`created_at >= since`) relative
    /// to `now`, or `None` for [`CostPeriod::AllTime`].
    #[must_use]
    pub fn since(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Last7Days => Some(now - chrono::Duration::days(7)),
            Self::Last30Days => Some(now - chrono::Duration::days(30)),
            Self::AllTime => None,
        }
    }

    /// Short chip label shown in the Settings → Usage & Cost period selector.
    #[must_use]
    pub const fn chip_label(self) -> &'static str {
        match self {
            Self::Last7Days => "7d",
            Self::Last30Days => "30d",
            Self::AllTime => "All",
        }
    }

    /// Heading label shown on the total spend card for this period.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Last7Days => "Last 7 days",
            Self::Last30Days => "This month",
            Self::AllTime => "All time",
        }
    }
}

/// Aggregated token usage and USD spend for one provider/model pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCostBreakdown {
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub request_count: u64,
    #[serde(default)]
    pub unpriced_requests: u64,
    pub usage: TokenUsage,
    pub cost_usd: f64,
}

/// Workspace-wide usage and spend summary across all recorded requests.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CostSummary {
    pub total_cost_usd: f64,
    pub total_requests: u64,
    #[serde(default)]
    pub unpriced_requests: u64,
    pub total_usage: TokenUsage,
    pub by_model: Vec<ModelCostBreakdown>,
}

impl CostSummary {
    /// Builds a [`CostSummary`] by aggregating per-model breakdowns, sorting
    /// highest-spend models first.
    #[must_use]
    pub fn from_breakdowns(mut by_model: Vec<ModelCostBreakdown>) -> Self {
        by_model.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| b.request_count.cmp(&a.request_count))
                .then_with(|| a.model_id.cmp(&b.model_id))
        });

        let mut total_cost_usd = 0.0;
        let mut total_requests = 0u64;
        let mut unpriced_requests = 0u64;
        let mut total_usage = TokenUsage::default();

        for item in &by_model {
            total_cost_usd += item.cost_usd;
            total_requests = total_requests.saturating_add(item.request_count);
            unpriced_requests = unpriced_requests.saturating_add(item.unpriced_requests);
            total_usage += item.usage;
        }

        Self {
            total_cost_usd,
            total_requests,
            unpriced_requests,
            total_usage,
            by_model,
        }
    }
}
