//! Tokens and cost of the open branch and of the whole chat.

use crate::provider::TokenUsage;

use super::ConversationTree;

impl ConversationTree {
    /// Aggregates token usage and per-turn estimated USD cost across the
    /// currently active branch in a single zero-allocation traversal.
    ///
    /// Each message on the active path is priced using its own recorded
    /// `provider_id` and `model_id` via [`Message::estimated_cost_usd`], so
    /// switching the composer's selected model never changes historical
    /// session cost. Messages without usage, provider/model metadata, or known
    /// pricing contribute `0.0` to the summed cost while still contributing
    /// any recorded tokens to the usage total.
    #[must_use]
    pub fn active_path_usage_and_cost(&self) -> (TokenUsage, f64) {
        let Some(active_leaf) = self.conversation.active_leaf else {
            return (TokenUsage::default(), 0.0);
        };
        let total = self.messages.len();
        if total == 0 {
            return (TokenUsage::default(), 0.0);
        }

        let mut usage = TokenUsage::default();
        let mut cost_usd = 0.0;
        let mut visited = 0usize;
        let mut cursor = Some(active_leaf);
        while let Some(id) = cursor {
            if visited >= total {
                break;
            }
            let Some(msg) = self.messages.get(&id) else {
                break;
            };
            if let Some(msg_usage) = msg.usage {
                usage += msg_usage;
            }
            if let Some(cost) = msg.estimated_cost_usd()
                && cost.is_finite()
                && cost >= 0.0
            {
                cost_usd += cost;
            }
            visited += 1;
            cursor = msg.parent_id;
        }
        (usage, cost_usd)
    }

    /// Counts the replies on the active branch whose cost is unknown and therefore missing
    /// from [`Self::active_path_usage_and_cost`].
    #[must_use]
    pub fn active_path_unknown_costs(&self) -> usize {
        self.current_active_path()
            .iter()
            .filter(|msg| msg.usage.is_some() && msg.estimated_cost_usd().is_none())
            .count()
    }

    /// Aggregates token usage across the currently active branch.
    #[must_use]
    pub fn active_path_usage(&self) -> TokenUsage {
        self.active_path_usage_and_cost().0
    }

    /// Aggregates per-turn estimated USD cost across the currently active branch.
    #[must_use]
    pub fn active_path_cost_usd(&self) -> f64 {
        self.active_path_usage_and_cost().1
    }

    /// Aggregates token usage across all messages in all branches of this conversation.
    #[must_use]
    pub fn total_usage(&self) -> TokenUsage {
        self.messages
            .values()
            .filter_map(|m| m.usage)
            .fold(TokenUsage::default(), |acc, u| acc + u)
    }
}
