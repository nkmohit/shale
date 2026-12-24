use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{DateTime, Datelike, Utc};
use shale_core::{
    CoreEvent, CostPeriod, CostSummary, Message, NotificationLevel, ProviderKind, SpendGuardrail,
    SpendScope, SpendStatus, TokenUsage, estimate_cost_for_model_at,
};

use super::resume::TurnProgress;
use super::scheduler::{
    BackgroundTaskCancel, BackgroundTaskGuard, BackgroundTaskKey, TrackedBackgroundTask,
};
use super::settings::handle_save_preferences;
use super::*;

/// Per-month deduplication state for spend guardrail threshold crossings.
#[derive(Debug, Clone)]
pub(super) struct BudgetAlertState {
    month_key: (i32, u32),
    pub(super) last_notified_status: SpendStatus,
}

impl Default for BudgetAlertState {
    fn default() -> Self {
        let now = Utc::now();
        Self {
            month_key: (now.year(), now.month()),
            last_notified_status: SpendStatus::Ok,
        }
    }
}

/// Cached cost analytics snapshots maintained incrementally in memory so
/// completed/cancelled/deleted turns do not rescan the `messages` table.
pub(super) struct CostSummaryCache {
    as_of: DateTime<Utc>,
    pub(super) summaries: HashMap<CostPeriod, CostSummary>,
}

pub(super) async fn handle_update_monthly_budget(
    state: &Arc<EngineState>,
    monthly_budget_usd: f64,
    warning_pct: Option<f64>,
    confirm_over_budget: Option<bool>,
) {
    let mut prefs = state.current_preferences();
    prefs.monthly_budget_usd = monthly_budget_usd;
    if let Some(pct) = warning_pct {
        prefs.budget_warning_pct = pct;
    }
    if let Some(confirm) = confirm_over_budget {
        prefs.confirm_over_budget_send = confirm;
    }
    handle_save_preferences(state, prefs).await;
}

/// Usage in `total` that is not part of `earlier`.
fn usage_added(total: TokenUsage, earlier: TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: total.input_tokens.saturating_sub(earlier.input_tokens),
        output_tokens: total.output_tokens.saturating_sub(earlier.output_tokens),
        reasoning_tokens: total
            .reasoning_tokens
            .saturating_sub(earlier.reasoning_tokens),
        cached_tokens: total.cached_tokens.saturating_sub(earlier.cached_tokens),
        cache_creation_tokens: total
            .cache_creation_tokens
            .saturating_sub(earlier.cache_creation_tokens),
    }
}

impl EngineState {
    /// Dispatches a tracked single-flight cost summary computation, deduplicating
    /// identical in-flight period requests and coalescing period switches to the
    /// latest requested period.
    pub(super) fn dispatch_cost_summary(self: &Arc<Self>, period: CostPeriod) {
        if let Ok(mut active) = self.active_cost_period.lock() {
            *active = period;
        }
        let Ok(mut reg) = self.background_tasks.lock() else {
            tracing::error!("background task registry mutex poisoned");
            return;
        };
        if reg.shutting_down || self.shutdown.is_cancelled() {
            return;
        }
        if reg.tasks.contains_key(&BackgroundTaskKey::CostSummary) {
            if reg.inflight_cost_period != Some(period) {
                reg.pending_cost_period = Some(period);
            } else {
                reg.pending_cost_period = None;
            }
            return;
        }

        let generation = reg.next_generation;
        reg.next_generation = reg.next_generation.wrapping_add(1);
        reg.inflight_cost_period = Some(period);
        reg.pending_cost_period = None;

        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        let task_cancel = cancel.clone();
        let state = Arc::clone(self);

        let handle = tokio::spawn(async move {
            let _guard = BackgroundTaskGuard {
                state: Arc::clone(&state),
                key: BackgroundTaskKey::CostSummary,
                generation,
            };
            let mut current_period = period;
            loop {
                state
                    .emit_cost_summary_for_period_cancellable(current_period, &task_cancel)
                    .await;

                let next_period = {
                    let Ok(mut reg) = state.background_tasks.lock() else {
                        break;
                    };
                    if reg.shutting_down || task_cancel.is_cancelled() {
                        reg.inflight_cost_period = None;
                        reg.pending_cost_period = None;
                        break;
                    }
                    match reg.pending_cost_period.take() {
                        Some(next) => {
                            reg.inflight_cost_period = Some(next);
                            Some(next)
                        }
                        None => {
                            reg.inflight_cost_period = None;
                            if reg
                                .tasks
                                .get(&BackgroundTaskKey::CostSummary)
                                .is_some_and(|entry| entry.generation == generation)
                            {
                                reg.tasks.remove(&BackgroundTaskKey::CostSummary);
                                state
                                    .active_background_task_count
                                    .store(reg.tasks.len(), Ordering::SeqCst);
                            }
                            None
                        }
                    }
                };

                match next_period {
                    Some(next) => current_period = next,
                    None => break,
                }
            }
        });

        reg.tasks.insert(
            BackgroundTaskKey::CostSummary,
            TrackedBackgroundTask {
                generation,
                cancel,
                handle: Some(handle),
            },
        );
        self.active_background_task_count
            .store(reg.tasks.len(), Ordering::SeqCst);
    }

    pub(super) async fn emit_cost_summary(self: &Arc<Self>) {
        let period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        self.emit_cost_summary_for_period(period).await;
    }

    pub(super) async fn emit_cost_summary_for_period(self: &Arc<Self>, period: CostPeriod) {
        let cancel = BackgroundTaskCancel::new(&self.shutdown);
        self.emit_cost_summary_for_period_cancellable(period, &cancel)
            .await;
    }

    pub(super) async fn emit_cost_summary_for_period_cancellable(
        self: &Arc<Self>,
        period: CostPeriod,
        cancel: &BackgroundTaskCancel,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let cancel_flag = cancel.flag();
        let bridge_cancel = cancel.clone();
        let bridge = tokio::spawn(async move {
            bridge_cancel.cancelled().await;
        });
        let now = Utc::now();
        let res = tokio::task::spawn_blocking(move || {
            if cancel_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let summary = store.compute_cost_summary_for_period(period, now)?;
            if cancel_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let monthly_summary = if period == CostPeriod::Last30Days {
                summary.clone()
            } else {
                store.compute_cost_summary_for_period(CostPeriod::Last30Days, now)?
            };
            Ok::<_, shale_store::StoreError>(Some((summary, monthly_summary)))
        })
        .await;

        bridge.abort();

        if cancel.is_cancelled() {
            return;
        }
        match res {
            Ok(Ok(Some((summary, monthly_summary)))) => {
                if let Ok(mut guard) = self.cost_cache.lock() {
                    let mut summaries = HashMap::new();
                    summaries.insert(CostPeriod::Last30Days, monthly_summary.clone());
                    summaries.insert(period, summary.clone());
                    *guard = Some(CostSummaryCache {
                        as_of: now,
                        summaries,
                    });
                }
                let superseded = self
                    .background_tasks
                    .lock()
                    .map(|reg| reg.pending_cost_period.is_some())
                    .unwrap_or(false);
                if !superseded {
                    let monthly_spend = monthly_summary.total_cost_usd;
                    self.emit(CoreEvent::CostSummaryUpdated {
                        period,
                        summary,
                        monthly_summary: Some(monthly_summary),
                    });
                    self.evaluate_monthly_spend_guardrail(monthly_spend);
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to compute cost summary");
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while computing cost summary");
            }
        }
    }

    /// Evaluates current monthly spend against configured guardrail thresholds and
    /// emits a single [`CoreEvent::BudgetThresholdCrossed`] (plus notification toast)
    /// per upward threshold crossing (`warning_pct` / `100%`) per calendar month.
    pub(super) fn evaluate_monthly_spend_guardrail(&self, current_monthly_spend_usd: f64) {
        let prefs = self.current_preferences();
        if prefs.monthly_budget_usd <= 0.0 || !prefs.monthly_budget_usd.is_finite() {
            return;
        }
        let warning_ratio = (prefs.budget_warning_pct / 100.0).clamp(0.01, 1.0);
        let guardrail = SpendGuardrail::from_budget_ratio(prefs.monthly_budget_usd, warning_ratio);
        let eval = guardrail.evaluate(SpendScope::Monthly, current_monthly_spend_usd, 0.0);

        let now = Utc::now();
        let current_month = (now.year(), now.month());
        let crossed = self.budget_alert_state.lock().ok().and_then(|mut alert| {
            if alert.month_key != current_month {
                alert.month_key = current_month;
                alert.last_notified_status = SpendStatus::Ok;
            }
            if eval.status > alert.last_notified_status {
                alert.last_notified_status = eval.status;
                Some(eval.status)
            } else {
                None
            }
        });

        match crossed {
            Some(SpendStatus::SoftLimitReached) => {
                let threshold_pct = prefs.budget_warning_pct.round().clamp(1.0, 99.0) as u8;
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                self.notify(
                    NotificationLevel::Warning,
                    format!("Monthly Spend Reached {threshold_pct}%"),
                    format!(
                        "${current_monthly_spend_usd:.2} of ${:.2} monthly budget used.",
                        prefs.monthly_budget_usd
                    ),
                );
            }
            Some(SpendStatus::HardLimitReached) => {
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct: 100,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                self.notify(
                    NotificationLevel::Error,
                    "Monthly Spend Cap Reached",
                    format!(
                        "${current_monthly_spend_usd:.2} reached your ${:.2} monthly budget.",
                        prefs.monthly_budget_usd
                    ),
                );
            }
            Some(SpendStatus::Ok) | None => {}
        }
    }

    pub(super) fn reevaluate_monthly_spend_guardrail_from_cache(&self) {
        let cached_monthly_spend = self.cost_cache.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|cache| cache.summaries.get(&CostPeriod::Last30Days))
                .map(|s| s.total_cost_usd)
        });
        if let Some(spend) = cached_monthly_spend {
            self.evaluate_monthly_spend_guardrail(spend);
        }
    }

    /// Incrementally applies a single newly finished request's usage to the
    /// in-memory [`CostSummaryCache`] and emits [`CoreEvent::CostSummaryUpdated`]
    /// without acquiring the SQLite store lock. `requested_at` selects the rates when
    /// `explicit_cost_usd` is absent.
    pub(super) async fn record_incremental_cost(
        self: &Arc<Self>,
        provider_kind: ProviderKind,
        model_id: &str,
        usage: TokenUsage,
        explicit_cost_usd: Option<f64>,
        requested_at: DateTime<Utc>,
    ) {
        if model_id.is_empty() {
            return;
        }
        let active_period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        let resolved_cost = explicit_cost_usd
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
            .or_else(|| estimate_cost_for_model_at(provider_kind, model_id, &usage, requested_at));

        let cached_event = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::Last30Days)
            {
                return None;
            }
            for summary in cache.summaries.values_mut() {
                summary.add_entry(provider_kind, model_id, usage, resolved_cost);
            }
            let summary = cache.summaries.get(&active_period)?.clone();
            let monthly_summary = cache.summaries.get(&CostPeriod::Last30Days)?.clone();
            Some((summary, monthly_summary))
        });

        if let Some((summary, monthly_summary)) = cached_event {
            let monthly_spend = monthly_summary.total_cost_usd;
            self.emit(CoreEvent::CostSummaryUpdated {
                period: active_period,
                summary,
                monthly_summary: Some(monthly_summary),
            });
            self.evaluate_monthly_spend_guardrail(monthly_spend);
        } else {
            self.emit_cost_summary_for_period(active_period).await;
        }
    }

    /// Incrementally records a completed/cancelled/errored assistant message's
    /// usage if present, doing zero work when `usage` is `None`.
    ///
    /// For a run that continued an existing reply, only the usage it added is new.
    pub(super) async fn record_message_cost(
        self: &Arc<Self>,
        message: &Message,
        progress: &TurnProgress,
    ) {
        let (Some(usage), Some(provider_kind), Some(model_id)) = (
            message.usage,
            message.provider_id,
            message.model_id.as_deref(),
        ) else {
            return;
        };
        let requested_at = if progress.is_resumed() {
            Utc::now()
        } else {
            message.created_at
        };
        match progress.earlier_usage() {
            Some(earlier) if earlier == usage => {}
            Some(earlier) => {
                self.record_continued_cost(
                    message,
                    provider_kind,
                    model_id,
                    earlier,
                    usage,
                    requested_at,
                )
                .await;
            }
            None => {
                self.record_incremental_cost(provider_kind, model_id, usage, None, requested_at)
                    .await;
            }
        }
    }

    /// Adds what a continuation at `continued_at` cost to the cached summaries.
    ///
    /// A period that already counts the message keeps it as one request, as a fresh
    /// scan of the `messages` table does. A period that starts after the message was
    /// written still gets the new usage, because that money was spent now.
    async fn record_continued_cost(
        self: &Arc<Self>,
        message: &Message,
        provider_kind: ProviderKind,
        model_id: &str,
        earlier: TokenUsage,
        total: TokenUsage,
        continued_at: DateTime<Utc>,
    ) {
        let added = usage_added(total, earlier);
        let added_cost = estimate_cost_for_model_at(provider_kind, model_id, &added, continued_at);
        let earlier_cost =
            estimate_cost_for_model_at(provider_kind, model_id, &earlier, message.created_at);
        let total_cost = earlier_cost.zip(added_cost).map(|(a, b)| a + b);

        let active_period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        let cached = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::Last30Days)
            {
                return None;
            }
            let as_of = cache.as_of;
            for (&period, summary) in &mut cache.summaries {
                let counts_message = period.since(as_of).is_none_or(|c| message.created_at >= c);
                if counts_message {
                    summary.remove_entry(provider_kind, model_id, earlier, earlier_cost);
                    summary.add_entry(provider_kind, model_id, total, total_cost);
                } else {
                    summary.add_entry(provider_kind, model_id, added, added_cost);
                }
            }
            let summary = cache.summaries.get(&active_period)?.clone();
            let monthly_summary = cache.summaries.get(&CostPeriod::Last30Days)?.clone();
            Some((summary, monthly_summary))
        });
        let Some((summary, monthly_summary)) = cached else {
            self.emit_cost_summary_for_period(active_period).await;
            return;
        };
        let monthly_spend = monthly_summary.total_cost_usd;
        self.emit(CoreEvent::CostSummaryUpdated {
            period: active_period,
            summary,
            monthly_summary: Some(monthly_summary),
        });
        self.evaluate_monthly_spend_guardrail(monthly_spend);
    }

    /// Incrementally subtracts usage entries belonging to a deleted
    /// conversation from the in-memory [`CostSummaryCache`] without rescanning
    /// the `messages` table. No-ops when the deleted conversation had no usage.
    pub(super) async fn remove_incremental_cost(
        self: &Arc<Self>,
        removed: &[(DateTime<Utc>, ProviderKind, String, TokenUsage)],
    ) {
        if removed.is_empty() {
            return;
        }
        let active_period = self
            .active_cost_period
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();

        let cached_event = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::Last30Days)
            {
                return None;
            }
            let as_of = cache.as_of;
            for (&period, summary) in &mut cache.summaries {
                let cutoff = period.since(as_of);
                for (created_at, kind, model, usage) in removed {
                    if cutoff.is_none_or(|c| *created_at >= c) {
                        let cost = estimate_cost_for_model_at(*kind, model, usage, *created_at);
                        summary.remove_entry(*kind, model, *usage, cost);
                    }
                }
            }
            let summary = cache.summaries.get(&active_period)?.clone();
            let monthly_summary = cache.summaries.get(&CostPeriod::Last30Days)?.clone();
            Some((summary, monthly_summary))
        });

        if let Some((summary, monthly_summary)) = cached_event {
            self.emit(CoreEvent::CostSummaryUpdated {
                period: active_period,
                summary,
                monthly_summary: Some(monthly_summary),
            });
        } else {
            self.emit_cost_summary_for_period(active_period).await;
        }
    }
}
