//! Full-text search hit and cost analytics models.

use chrono::{DateTime, Datelike, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{ConversationId, FolderId, MessageId};
use crate::provider::{ProviderKind, TokenUsage};
use crate::reply_pricing::ReplyPricing;
use crate::tree::Role;
use crate::usage_by_day::UsageTotals;

/// Marker inserted before a matched term in [`SearchHit::snippet`].
///
/// The markers are private-use characters, not tags such as `<mark>`, because
/// messages about HTML contain those literally. Snippet builders drop the two
/// characters from the message text, so every marker is a real match boundary.
pub const SNIPPET_OPEN: char = '\u{E000}';
/// Marker inserted after a matched term in [`SearchHit::snippet`].
pub const SNIPPET_CLOSE: char = '\u{E001}';

/// Which indexed field produced a [`SearchHit`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchHitSource {
    /// Matched the message body (`messages.content`).
    #[default]
    Content,
    /// Matched the message's reasoning trace (`messages.reasoning`).
    Reasoning,
    /// Matched tool call metadata, arguments, or output (`messages.tool_calls_json`).
    ToolOutput,
    /// Matched an attachment's name or decoded plain-text content (`messages.attachments_json`).
    Attachment,
    /// Matched the conversation's title (`conversations.title`).
    Title,
}

impl SearchHitSource {
    /// Badge label shown beside a hit in Global Search, or `None` for ordinary body hits.
    #[must_use]
    pub const fn badge_label(self) -> Option<&'static str> {
        match self {
            Self::Content => None,
            Self::Reasoning => Some("Reasoning"),
            Self::ToolOutput => Some("Tool output"),
            Self::Attachment => Some("Attachment"),
            Self::Title => Some("Title"),
        }
    }
}

/// How archived conversations are handled during full-text search.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchArchivedScope {
    /// Hide archived conversations (default).
    #[default]
    Exclude,
    /// Search both active and archived conversations.
    Include,
    /// Restrict results to archived conversations only.
    Only,
}

impl SearchArchivedScope {
    /// Cycles to the next scope in Global Search (`Exclude -> Include -> Only -> Exclude`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Exclude => Self::Include,
            Self::Include => Self::Only,
            Self::Only => Self::Exclude,
        }
    }
}

/// Single full-text search result matching a message or conversation title in SQLite FTS5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub conversation_id: ConversationId,
    pub conversation_title: String,
    /// Backing message identifier, or `None` when [`Self::source`] is [`SearchHitSource::Title`].
    pub message_id: Option<MessageId>,
    /// Excerpt of the matched field. Matches are enclosed in [`SNIPPET_OPEN`] and
    /// [`SNIPPET_CLOSE`], which never occur in the excerpt's own text.
    pub snippet: String,
    pub role: Role,
    pub created_at: DateTime<Utc>,
    /// Whether the full backing message contains code markers (`` ` ``).
    #[serde(default)]
    pub has_code: bool,
    /// Which indexed field matched the query.
    #[serde(default)]
    pub source: SearchHitSource,
    /// Additional matching messages in the same conversation when grouped by chat.
    #[serde(default)]
    pub more_in_conversation: usize,
    /// Whether the hit's conversation is archived.
    #[serde(default)]
    pub archived: bool,
    /// Folder containing the hit's conversation, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<FolderId>,
    /// Normalized lowercase tags associated with the hit's conversation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Sort order for full-text conversation search results.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    /// FTS5 BM25 relevance (best match first), breaking ties by newest message.
    #[default]
    Relevance,
    /// Most recent matching messages first (`created_at DESC`, then insertion order).
    Newest,
}

/// Filter, sort, grouping, and paging options for full-text conversation search.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptions {
    /// Optional author role constraint applied before paging.
    #[serde(default)]
    pub role: Option<Role>,
    /// When `true`, restrict results to messages containing code markers (`` ` ``).
    #[serde(default)]
    pub has_code: bool,
    /// Sort order for returned hits.
    #[serde(default)]
    pub sort: SearchSort,
    /// When `true`, collapse results to the best hit per conversation and
    /// populate [`SearchHit::more_in_conversation`].
    #[serde(default)]
    pub group_by_conversation: bool,
    /// Zero-based row offset into the ranked result set.
    #[serde(default)]
    pub offset: usize,
    /// Optional conversation scope used when expanding a grouped chat's hits.
    #[serde(default)]
    pub conversation_id: Option<ConversationId>,
    /// How archived conversations are handled (`Exclude` by default).
    #[serde(default)]
    pub archived: SearchArchivedScope,
    /// Optional tag filter applied before paging (normalized against `conversation_tags`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Optional folder filter applied recursively over nested `folders.parent_id` subtrees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<FolderId>,
}

/// One page of full-text search results plus paging and truncation metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    /// Whether at least one more result exists past `offset + hits.len()`.
    #[serde(default)]
    pub has_more: bool,
    /// Server-side query latency in milliseconds.
    pub elapsed_ms: u64,
    /// Whether trailing query terms or unspaced-script characters were ignored.
    #[serde(default)]
    pub query_truncated: bool,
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
    /// Current UTC calendar month. The monthly budget, its alerts, and the
    /// sidebar meter all use this period.
    ThisMonth,
    /// All recorded messages with no date cutoff.
    AllTime,
}

impl CostPeriod {
    /// Every period, in the order Settings shows them.
    pub const ALL: [Self; 4] = [
        Self::Last7Days,
        Self::Last30Days,
        Self::ThisMonth,
        Self::AllTime,
    ];

    /// Computes the inclusive UTC lower bound (`created_at >= since`) relative
    /// to `now`, or `None` for [`CostPeriod::AllTime`].
    #[must_use]
    pub fn since(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Last7Days => Some(now - chrono::Duration::days(7)),
            Self::Last30Days => Some(now - chrono::Duration::days(30)),
            Self::ThisMonth => now
                .date_naive()
                .with_day(1)
                .map(|first| first.and_time(NaiveTime::MIN).and_utc()),
            Self::AllTime => None,
        }
    }

    /// Short chip label shown in the Settings → Usage & Cost period selector.
    #[must_use]
    pub const fn chip_label(self) -> &'static str {
        match self {
            Self::Last7Days => "7d",
            Self::Last30Days => "30d",
            Self::ThisMonth => "Month",
            Self::AllTime => "All",
        }
    }

    /// Heading label shown on the total spend card for this period.
    #[must_use]
    pub const fn heading(self) -> &'static str {
        match self {
            Self::Last7Days => "Last 7 days",
            Self::Last30Days => "Last 30 days",
            Self::ThisMonth => "This month",
            Self::AllTime => "All time",
        }
    }
}

/// Feature that issued a billed request, recorded with each usage ledger entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    Chat,
    Arena,
    QuickAsk,
    Title,
    Compaction,
}

/// One billed request as kept in the usage ledger.
///
/// Entries outlive the conversation they came from, so this type must never
/// carry message text, titles, or conversation/message identifiers.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    pub source: UsageSource,
    pub provider_kind: ProviderKind,
    pub model_id: String,
    pub occurred_at: DateTime<Utc>,
    pub usage: TokenUsage,
    /// Pictures that the request made. Some models are sold per picture.
    pub generated_images: u64,
    /// Cost from provider-reported pricing. `None` prices the tokens with `pricing`, or without
    /// that from the built-in table, whenever a summary is computed.
    pub cost_usd: Option<f64>,
    /// Price of the server, see [`crate::Message::pricing`].
    pub pricing: Option<ReplyPricing>,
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

impl ModelCostBreakdown {
    #[must_use]
    pub const fn totals(&self) -> UsageTotals {
        UsageTotals {
            request_count: self.request_count,
            unpriced_requests: self.unpriced_requests,
            usage: self.usage,
            cost_usd: self.cost_usd,
        }
    }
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

    /// Incrementally adds one request's token usage and optional USD cost to
    /// this summary, preserving sorted per-model breakdowns and totals.
    pub fn add_entry(
        &mut self,
        provider_kind: ProviderKind,
        model_id: impl Into<String>,
        usage: TokenUsage,
        cost_usd: Option<f64>,
    ) {
        let model_id = model_id.into();
        let valid_cost = cost_usd.filter(|usd| usd.is_finite() && *usd >= 0.0);
        if let Some(existing) = self
            .by_model
            .iter_mut()
            .find(|b| b.provider_kind == provider_kind && b.model_id == model_id)
        {
            existing.request_count = existing.request_count.saturating_add(1);
            existing.usage += usage;
            match valid_cost {
                Some(usd) => existing.cost_usd += usd,
                None => existing.unpriced_requests = existing.unpriced_requests.saturating_add(1),
            }
        } else {
            self.by_model.push(ModelCostBreakdown {
                provider_kind,
                model_id,
                request_count: 1,
                unpriced_requests: u64::from(valid_cost.is_none()),
                usage,
                cost_usd: valid_cost.unwrap_or(0.0),
            });
        }
        *self = Self::from_breakdowns(std::mem::take(&mut self.by_model));
    }

    /// Incrementally removes one request's token usage and optional USD cost
    /// from this summary, dropping any model breakdown whose request count
    /// reaches zero and recomputing totals.
    pub fn remove_entry(
        &mut self,
        provider_kind: ProviderKind,
        model_id: &str,
        usage: TokenUsage,
        cost_usd: Option<f64>,
    ) {
        let valid_cost = cost_usd.filter(|usd| usd.is_finite() && *usd >= 0.0);
        if let Some(pos) = self
            .by_model
            .iter()
            .position(|b| b.provider_kind == provider_kind && b.model_id == model_id)
        {
            let existing = &mut self.by_model[pos];
            existing.request_count = existing.request_count.saturating_sub(1);
            existing.usage = TokenUsage {
                input_tokens: existing
                    .usage
                    .input_tokens
                    .saturating_sub(usage.input_tokens),
                output_tokens: existing
                    .usage
                    .output_tokens
                    .saturating_sub(usage.output_tokens),
                reasoning_tokens: existing
                    .usage
                    .reasoning_tokens
                    .saturating_sub(usage.reasoning_tokens),
                cached_tokens: existing
                    .usage
                    .cached_tokens
                    .saturating_sub(usage.cached_tokens),
                cache_creation_tokens: existing
                    .usage
                    .cache_creation_tokens
                    .saturating_sub(usage.cache_creation_tokens),
                provider_cost_usd: None,
            };
            match valid_cost {
                Some(usd) => {
                    let next = (existing.cost_usd - usd).max(0.0);
                    existing.cost_usd = if next < 1e-12 { 0.0 } else { next };
                }
                None => {
                    existing.unpriced_requests = existing.unpriced_requests.saturating_sub(1);
                }
            }
            if existing.request_count == 0 {
                self.by_model.swap_remove(pos);
            }
            *self = Self::from_breakdowns(std::mem::take(&mut self.by_model));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_month_starts_at_the_utc_calendar_month_boundary() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let start = at("2026-03-01T00:00:00Z");
        for now in [
            "2026-03-01T00:00:00Z",
            "2026-03-15T12:30:00Z",
            "2026-03-31T23:59:59Z",
        ] {
            assert_eq!(CostPeriod::ThisMonth.since(at(now)), Some(start));
        }
        assert_eq!(CostPeriod::ThisMonth.heading(), "This month");
        assert_eq!(CostPeriod::Last30Days.heading(), "Last 30 days");
    }

    #[test]
    fn cost_summary_add_and_remove_entry_maintains_totals_and_sorting() {
        let mut summary = CostSummary::default();
        let u1 = TokenUsage {
            input_tokens: 1_000,
            output_tokens: 500,
            reasoning_tokens: 100,
            cached_tokens: 200,
            cache_creation_tokens: 50,
            provider_cost_usd: None,
        };
        let u2 = TokenUsage {
            input_tokens: 2_000,
            output_tokens: 1_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };

        summary.add_entry(ProviderKind::OpenAi, "gpt-4o", u1, Some(0.10));
        summary.add_entry(ProviderKind::Anthropic, "claude-opus-4-7", u2, Some(0.50));
        summary.add_entry(ProviderKind::OpenRouter, "unpriced-model", u1, None);

        assert_eq!(summary.total_requests, 3);
        assert_eq!(summary.unpriced_requests, 1);
        assert!((summary.total_cost_usd - 0.60).abs() < 1e-12);
        assert_eq!(summary.by_model[0].model_id, "claude-opus-4-7");
        assert_eq!(summary.by_model[1].model_id, "gpt-4o");
        assert_eq!(summary.by_model[2].model_id, "unpriced-model");

        // Remove the highest-cost entry; ordering and totals update cleanly.
        summary.remove_entry(ProviderKind::Anthropic, "claude-opus-4-7", u2, Some(0.50));
        assert_eq!(summary.total_requests, 2);
        assert_eq!(summary.unpriced_requests, 1);
        assert!((summary.total_cost_usd - 0.10).abs() < 1e-12);
        assert_eq!(summary.by_model.len(), 2);
        assert_eq!(summary.by_model[0].model_id, "gpt-4o");

        // Remove the unpriced entry.
        summary.remove_entry(ProviderKind::OpenRouter, "unpriced-model", u1, None);
        assert_eq!(summary.total_requests, 1);
        assert_eq!(summary.unpriced_requests, 0);
        assert_eq!(summary.by_model.len(), 1);

        // Remove the final entry -> back to empty.
        summary.remove_entry(ProviderKind::OpenAi, "gpt-4o", u1, Some(0.10));
        assert_eq!(summary, CostSummary::default());
    }
}
