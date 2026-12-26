//! Costs and prices: the monthly budget, estimates and the question before a paid request.

use std::sync::Arc;

use shale_core::{
    AppCommand, BudgetStatus, ContextWindowBudget, ConversationId, CostPeriod, CostSummary,
    Message, MessageId, ModelParams, NotificationLevel, ProviderId, ProviderKind, SpendGuardrail,
    SpendScope, SpendStatus, TokenUsage, estimate_turn_cost_usd, next_image_price_usd,
    reserved_output_tokens,
};

use crate::context_gauge::{NextRequest, NextTurnEstimate};

use super::ShaleUiState;
use super::types::{AppMode, SettingsTab};

/// Conversation action that calls the active model outside the composer's own send path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaidAction {
    Regenerate,
    Continue,
    CompactBranch,
    RegenerateTitle,
}

impl PaidAction {
    /// Button label that confirms the action from the over-budget banner.
    #[must_use]
    pub const fn confirm_label(self) -> &'static str {
        match self {
            Self::Regenerate => "Regenerate anyway",
            Self::Continue => "Continue anyway",
            Self::CompactBranch => "Compact anyway",
            Self::RegenerateTitle => "Retitle anyway",
        }
    }

    /// Notice title shown when the held action is dropped before the user confirms it.
    #[must_use]
    pub const fn dropped_title(self) -> &'static str {
        match self {
            Self::Regenerate => "Regenerate Cancelled",
            Self::Continue => "Continue Cancelled",
            Self::CompactBranch => "Compact Cancelled",
            Self::RegenerateTitle => "Retitle Cancelled",
        }
    }
}

/// Command held back by the over-budget confirmation, replayed unchanged once confirmed.
///
/// The other fields record what the command was built from. It is only valid while they still
/// match the UI state, so a confirmation never bills a model or branch the user has left.
#[derive(Debug, Clone)]
pub struct PendingPaidCommand {
    pub action: PaidAction,
    pub conversation_id: ConversationId,
    pub active_leaf: Option<MessageId>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub params: ModelParams,
    pub use_knowledge: bool,
    /// Model that `command` will be billed for, as named in the question. It can differ from
    /// `model_id`, see [`AutoTitleMode::title_model_id`].
    pub billed_model_id: Option<String>,
    pub command: AppCommand,
}

impl ShaleUiState {
    /// Number of times the token counts of the next request were worked out.
    #[cfg(test)]
    pub(crate) fn next_turn_computations(&self) -> u64 {
        self.context_gauge.computations()
    }

    /// Selects a Usage & Cost reporting period and switches `cost_summary` to
    /// the latest real database summary cached for that period (or empty until
    /// the backend responds). The caller requests the period from the engine.
    pub fn select_cost_period(&mut self, period: CostPeriod) {
        self.cost_period = period;
        self.usage_failures.remove(&period);
        self.awaited_usage_period = Some(period);
        self.cost_summary = self
            .cost_summaries
            .get(&period)
            .cloned()
            .unwrap_or_default();
    }

    /// Returns the selected period if the Usage & Cost page is open without its chart and
    /// nobody has asked for it yet, and marks it as requested. Every window has its own
    /// period, and the engine sends only those that were asked for.
    pub(crate) fn take_missing_usage_period(&mut self) -> Option<CostPeriod> {
        let period = self.cost_period;
        let is_missing = self.mode == AppMode::Settings
            && self.settings_tab == SettingsTab::UsageCost
            && !self.usage_charts.contains_key(&period)
            && !self.usage_failures.contains(&period)
            && self.awaited_usage_period != Some(period);
        is_missing.then(|| {
            self.awaited_usage_period = Some(period);
            period
        })
    }

    /// Returns the real database cost summary for the currently selected period
    /// (`7d`, `30d`, `Month`, or `All`), with zero fabricated scaling.
    #[must_use]
    pub fn displayed_cost_summary(&self) -> CostSummary {
        self.cost_summaries
            .get(&self.cost_period)
            .cloned()
            .unwrap_or_else(|| self.cost_summary.clone())
    }

    /// Returns the calendar-month ("This month") spend summary for the sidebar
    /// meter, independent of the Settings period selector.
    #[must_use]
    pub fn monthly_cost_summary(&self) -> &CostSummary {
        &self.monthly_cost_summary
    }

    /// Computes the live next-turn [`ContextWindowBudget`] across the active thread's
    /// instructions ([`Self::next_turn_instructions`], which include those of its folder),
    /// the `O(1)` cached active conversation path token sum, staged draft attachments,
    /// current composer `draft_text`, MCP tool definitions, and knowledge passages, measured
    /// against the context window minus the output the request reserves, or against the
    /// largest prompt the provider accepts when that is less.
    ///
    /// Repeated calls with unchanged inputs return the previous result.
    #[must_use]
    pub fn next_turn_context_budget(&self, draft_text: &str) -> ContextWindowBudget {
        self.next_turn_estimate(draft_text).budget
    }

    /// Returns `true` when the active model's context window is known and the next turn
    /// exceeds it (including reserved output tokens and documented provider input caps).
    #[must_use]
    pub fn is_next_turn_over_context(&self, draft_text: &str) -> bool {
        let estimate = self.next_turn_estimate(draft_text);
        estimate.context_window_known && estimate.budget.is_over_budget()
    }

    /// Every token count that the composer and the inspector show for the next request.
    pub(crate) fn next_turn_estimate(&self, draft_text: &str) -> Arc<NextTurnEstimate> {
        let system_prompt = self.next_turn_instructions().system_prompt();
        let model = self.composer_model();
        let info = self.model_info(model.provider, &model.model_id);
        self.ensure_active_path_cache();
        let path_cache = self.active_path_cache.borrow();

        self.context_gauge.estimate(&NextRequest {
            conversation_id: path_cache.conversation_id,
            path_rows: &path_cache.row_index_by_id,
            provider: model.provider,
            model_id: &model.model_id,
            context_window: self.known_context_window_of(&model),
            reserved_output_tokens: reserved_output_tokens(
                model.provider,
                &model.model_id,
                self.model_params.max_tokens,
                info.map_or(0, |m| m.max_output_tokens),
            ),
            system_prompt: system_prompt.as_deref(),
            history_text_tokens: path_cache.history_tokens,
            history_images: &path_cache.history_images,
            draft_text,
            draft_attachments: &self.composer_attachments,
            // The engine looks nothing up while no folder of the conversation has indexed text.
            uses_knowledge: self.knowledge_rag_enabled
                && self
                    .active_knowledge_folders()
                    .any(|folder| folder.chunk_count > 0),
            offers_tools: self.model_params.tools_enabled && !self.active_model_lacks_tools(),
            image_rule: self.image_token_rule(),
        })
    }

    /// Estimates the USD cost for the next turn given `estimated_input_tokens` and the
    /// composer model's configured `max_tokens` (falling back to 1024 output tokens).
    #[must_use]
    pub fn estimated_next_turn_cost_usd(&self, estimated_input_tokens: usize) -> Option<f64> {
        let max_out = self.model_params.max_tokens.unwrap_or(1024);
        let model = self.composer_model();
        let pricing = self.request_pricing(model.provider_id, model.provider, &model.model_id);
        match pricing {
            Some(pricing) => pricing.cost_usd(
                &TokenUsage {
                    input_tokens: u64::try_from(estimated_input_tokens).unwrap_or(u64::MAX),
                    output_tokens: u64::from(max_out),
                    ..TokenUsage::default()
                },
                1,
            ),
            None => estimate_turn_cost_usd(
                model.provider,
                &model.model_id,
                estimated_input_tokens,
                max_out,
            ),
        }
    }

    /// Estimates the USD cost of sending `draft`: the price of one picture when it asks for
    /// one, else [`estimated_next_turn_cost_usd`](Self::estimated_next_turn_cost_usd).
    /// `None` means that the price is unknown.
    #[must_use]
    pub fn draft_cost_usd(&self, draft: &str, estimated_input_tokens: usize) -> Option<f64> {
        if self.draft_makes_image(draft) {
            let (_, provider, model_id) = self.draft_image_target(draft)?;
            return next_image_price_usd(provider, &model_id);
        }
        self.estimated_next_turn_cost_usd(estimated_input_tokens)
    }

    /// Evaluates the current calendar month's spend against `monthly_budget_usd`
    /// and `budget_warning_pct`.
    #[must_use]
    pub fn monthly_spend_status(&self) -> SpendStatus {
        self.monthly_spend_status_with(0.0)
    }

    /// [`monthly_spend_status`](Self::monthly_spend_status) after spending `next_usd` more.
    #[must_use]
    pub fn monthly_spend_status_with(&self, next_usd: f64) -> SpendStatus {
        if self.monthly_budget_usd <= 0.0 || !self.monthly_budget_usd.is_finite() {
            return SpendStatus::Ok;
        }
        let warning_ratio = (self.budget_warning_pct / 100.0).clamp(0.01, 1.0);
        let guardrail = SpendGuardrail::from_budget_ratio(self.monthly_budget_usd, warning_ratio);
        guardrail
            .evaluate(
                SpendScope::Monthly,
                self.monthly_cost_summary().total_cost_usd,
                next_usd,
            )
            .status
    }

    /// Single budget gate for every action that calls a model: returns `true` when it must
    /// wait for the user's confirmation. Requests that are known to be free pass.
    #[must_use]
    pub fn requires_over_budget_confirm(&self, may_cost_money: bool) -> bool {
        self.requires_over_budget_confirm_for(may_cost_money, 0.0)
    }

    /// [`Self::requires_over_budget_confirm`] for a request with a known price, such as one
    /// picture.
    pub(crate) fn requires_over_budget_confirm_for(
        &self,
        may_cost_money: bool,
        next_usd: f64,
    ) -> bool {
        may_cost_money
            && self.confirm_over_budget_send
            && self.monthly_spend_status_with(next_usd) == SpendStatus::HardLimitReached
    }

    /// The reply that a continue command extends. It is continued with its own model.
    fn continued_reply(&self, command: &AppCommand) -> Option<&Message> {
        let AppCommand::ContinueReply {
            assistant_message_id,
            ..
        } = command
        else {
            return None;
        };
        self.active_tree.as_ref()?.get(*assistant_message_id)
    }

    /// Returns the provider that the engine will call for a conversation command.
    pub(crate) fn billed_provider(&self, command: &AppCommand) -> ProviderKind {
        // A picture is made again by its own model.
        if let AppCommand::Regenerate { provider, .. } = command {
            return *provider;
        }
        self.continued_reply(command)
            .and_then(|reply| reply.provider_id)
            .unwrap_or(self.active_provider)
    }

    /// Returns the model that the engine will call, and bill, for a conversation command.
    fn billed_model_id<'a>(&'a self, command: &'a AppCommand) -> Option<&'a str> {
        match command {
            AppCommand::ContinueReply { .. } => self
                .continued_reply(command)
                .and_then(|reply| reply.model_id.as_deref()),
            AppCommand::RegenerateTitle {
                provider, model_id, ..
            } => Some(self.auto_title_mode.title_model_id(*provider, model_id)),
            AppCommand::SendMessage { model_id, .. }
            | AppCommand::Regenerate { model_id, .. }
            | AppCommand::CompactBranch { model_id, .. } => Some(model_id),
            _ => None,
        }
    }

    /// Whether the request of a conversation command is not known to be free.
    pub(crate) fn may_cost_money(&self, command: &AppCommand) -> bool {
        let provider_id = match command {
            AppCommand::ContinueReply { provider_id, .. }
            | AppCommand::Regenerate { provider_id, .. }
            | AppCommand::RegenerateTitle { provider_id, .. }
            | AppCommand::SendMessage { provider_id, .. }
            | AppCommand::CompactBranch { provider_id, .. } => *provider_id,
            _ => self.active_provider_id,
        };
        let model_id = self
            .billed_model_id(command)
            .unwrap_or(&self.active_model_id);
        !self.is_free_request(provider_id, self.billed_provider(command), model_id)
    }

    /// The known price of the picture that `command` makes again. Zero for every other request
    /// and for an unknown price, as in the composer.
    pub(crate) fn regenerated_picture_usd(&self, command: &AppCommand) -> f64 {
        match command {
            AppCommand::Regenerate {
                provider, model_id, ..
            } if self.is_image_model(*provider, model_id) => {
                next_image_price_usd(*provider, model_id).unwrap_or(0.0)
            }
            _ => 0.0,
        }
    }

    /// Whether `command` has to wait for the over-budget confirmation.
    pub(crate) fn command_requires_over_budget_confirm(&self, command: &AppCommand) -> bool {
        self.requires_over_budget_confirm_for(
            self.may_cost_money(command),
            self.regenerated_picture_usd(command),
        )
    }

    /// Holds `command`, just built from the current state, until the user confirms it.
    /// Only one over-budget question is open at a time, so this replaces any other.
    pub fn hold_paid_command(
        &mut self,
        action: PaidAction,
        conversation_id: ConversationId,
        command: AppCommand,
    ) {
        self.clear_over_budget_confirms();
        self.pending_paid_command = Some(PendingPaidCommand {
            action,
            conversation_id,
            active_leaf: self
                .active_tree
                .as_ref()
                .and_then(|tree| tree.conversation().active_leaf),
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            params: self.model_params.clone(),
            use_knowledge: self.uses_knowledge(),
            billed_model_id: self.billed_model_id(&command).map(str::to_owned),
            command,
        });
    }

    /// Returns the command that is waiting for the over-budget confirmation, if any.
    ///
    /// This is the one way to ask whether a command is held. A command whose conversation,
    /// branch, model or parameters are no longer the active ones, or that no longer needs a
    /// confirmation, does not count: it must not be shown or confirmed, and
    /// [`Self::drop_stale_over_budget_confirms`] removes it.
    #[must_use]
    pub fn active_pending_paid_command(&self) -> Option<&PendingPaidCommand> {
        let conversation = self.active_tree.as_ref()?.conversation();
        self.pending_paid_command.as_ref().filter(|pending| {
            pending.conversation_id == conversation.id
                && pending.active_leaf == conversation.active_leaf
                && pending.provider_id == self.active_provider_id
                && pending.provider == self.active_provider
                && pending.model_id == self.active_model_id
                && pending.params == self.model_params
                && pending.use_knowledge == self.uses_knowledge()
                && pending.billed_model_id.as_deref() == self.billed_model_id(&pending.command)
                && self.command_requires_over_budget_confirm(&pending.command)
        })
    }

    /// Drops every over-budget question that no longer applies.
    ///
    /// Once the budget is raised, no question is needed: drafts stay in their inputs, ready to
    /// be sent. A held command is also dropped when it no longer matches the active model, chat
    /// or branch. The user is told, and can start the action again with what is on screen now.
    pub fn drop_stale_over_budget_confirms(&mut self) {
        if !self.requires_over_budget_confirm_for(true, self.held_draft_cost_usd) {
            self.pending_over_budget_confirm = false;
        }
        if !self.requires_over_budget_confirm(true) {
            self.pending_arena_over_budget_confirm = false;
            self.pending_arena_retry_column = None;
            self.quick_ask.pending_over_budget_confirm = None;
        }
        if self.active_pending_paid_command().is_some() {
            return;
        }
        if let Some(pending) = self.pending_paid_command.take() {
            self.push_notification(
                NotificationLevel::Info,
                pending.action.dropped_title(),
                "The model, settings, budget, chat or branch changed before you confirmed. Nothing was sent.",
            );
        }
    }

    /// Drops any pending over-context confirmation and its carried over-budget approval.
    pub fn clear_over_context_confirm(&mut self) {
        self.pending_over_context_confirm = false;
        self.pending_over_context_bypass_budget = false;
    }

    /// Drops every request that is waiting for an over-budget confirmation.
    pub fn clear_over_budget_confirms(&mut self) {
        self.pending_over_budget_confirm = false;
        self.pending_over_context_bypass_budget = false;
        self.pending_arena_over_budget_confirm = false;
        self.pending_arena_retry_column = None;
        self.pending_arena_leave = None;
        self.pending_paid_command = None;
        self.quick_ask.pending_over_budget_confirm = None;
    }

    /// Counts the requests of this month that the spend meter and the budget leave out,
    /// because their cost is unknown.
    #[must_use]
    pub fn monthly_unknown_costs(&self) -> u64 {
        self.monthly_cost_summary().unpriced_requests
    }

    /// Returns a human-readable budget health label (`"healthy"`, `"warning"`, or `"critical"`).
    #[must_use]
    pub const fn budget_status_label(status: BudgetStatus) -> &'static str {
        match status {
            BudgetStatus::Healthy => "healthy",
            BudgetStatus::Warning => "warning",
            BudgetStatus::Critical => "critical",
        }
    }
}
