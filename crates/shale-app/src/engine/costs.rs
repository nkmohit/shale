use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::{DateTime, Datelike, FixedOffset, Local, NaiveDate, TimeZone as _, Utc};
use shale_core::usage_by_day::{UsageByDay, UsageTotals};
use shale_core::{
    CoreEvent, CostPeriod, CostSummary, Message, NotificationLevel, ProviderConfig, ProviderKind,
    ReplyPricing, SpendGuardrail, SpendScope, SpendStatus, TokenUsage, UsageRecord,
    estimate_cost_with_images_at,
};

use super::preferences::edit_stored_preferences;
use super::resume::RunUsage;
use super::scheduler::{
    BackgroundTaskCancel, BackgroundTaskGuard, BackgroundTaskKey, TrackedBackgroundTask,
};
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

/// Spend of the current calendar month as the budget sees it.
#[derive(Debug, Clone, Copy)]
pub(super) struct MonthlySpend {
    pub(super) known_usd: f64,
    /// Requests that cost an unknown amount and are therefore missing from `known_usd`.
    unknown_requests: u64,
}

impl MonthlySpend {
    fn of(summary: &CostSummary) -> Self {
        Self {
            known_usd: summary.total_cost_usd,
            unknown_requests: summary.unpriced_requests,
        }
    }

    /// Sentence to append to a budget alert, empty if every cost is known.
    fn unknown_note(self) -> String {
        shale_core::unknown_cost_note(self.unknown_requests)
            .map_or_else(String::new, |note| format!(" {note}"))
    }
}

/// Cached cost analytics snapshots maintained incrementally in memory so
/// completed/cancelled turns do not rescan the usage ledger.
pub(super) struct CostSummaryCache {
    as_of: DateTime<Utc>,
    pub(super) summaries: HashMap<CostPeriod, CostSummary>,
    /// Daily usage of the same periods, each made from the same rows as its summary.
    by_day: HashMap<CostPeriod, UsageByDay>,
}

/// UTC offset of the user's time zone at `instant`.
pub(super) fn local_offset_at(instant: DateTime<Utc>) -> FixedOffset {
    Local.offset_from_utc_datetime(&instant.naive_utc())
}

/// Calendar day on which `instant` falls for the user.
pub(super) fn local_day_of(instant: DateTime<Utc>) -> NaiveDate {
    instant
        .with_timezone(&local_offset_at(instant))
        .date_naive()
}

impl CostSummaryCache {
    /// Whether the cached [`CostPeriod::ThisMonth`] summary still describes the
    /// calendar month containing `now`.
    fn covers_month_of(&self, now: DateTime<Utc>) -> bool {
        CostPeriod::ThisMonth.since(self.as_of) == CostPeriod::ThisMonth.since(now)
    }

    /// Figures of `period` and of the month, or `None` if `period` is not cached.
    fn update_of(&self, period: CostPeriod) -> Option<CostUpdate> {
        let mut days = vec![(period, self.by_day.get(&period)?.clone())];
        if period != CostPeriod::ThisMonth {
            let month = self.by_day.get(&CostPeriod::ThisMonth)?.clone();
            days.push((CostPeriod::ThisMonth, month));
        }
        Some(CostUpdate {
            period,
            summary: self.summaries.get(&period)?.clone(),
            monthly_summary: self.summaries.get(&CostPeriod::ThisMonth)?.clone(),
            days,
        })
    }
}

/// Figures sent to the windows after a refresh or a finished request.
struct CostUpdate {
    period: CostPeriod,
    summary: CostSummary,
    monthly_summary: CostSummary,
    /// Days of `period`, then of the month if that is another period. The total of the
    /// month is always sent, so a window that shows the month needs its days as well.
    days: Vec<(CostPeriod, UsageByDay)>,
}

/// Changes only the budget fields of the stored preferences.
pub(super) async fn handle_update_monthly_budget(
    state: &Arc<EngineState>,
    monthly_budget_usd: f64,
    warning_pct: Option<f64>,
    confirm_over_budget: Option<bool>,
) {
    edit_stored_preferences(state, |prefs| {
        prefs.monthly_budget_usd = monthly_budget_usd;
        if let Some(pct) = warning_pct {
            prefs.budget_warning_pct = pct;
        }
        if let Some(confirm) = confirm_over_budget {
            prefs.confirm_over_budget_send = confirm;
        }
    })
    .await;
}

impl EngineState {
    /// Dispatches a tracked single-flight cost summary computation, deduplicating
    /// identical requests. Every requested period is answered, because each window
    /// has its own period and waits for it.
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
            if reg.inflight_cost_period != Some(period)
                && !reg.pending_cost_periods.contains(&period)
            {
                reg.pending_cost_periods.push(period);
            }
            return;
        }

        let generation = reg.next_generation;
        reg.next_generation = reg.next_generation.wrapping_add(1);
        reg.inflight_cost_period = Some(period);
        reg.pending_cost_periods.clear();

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
                        reg.pending_cost_periods.clear();
                        break;
                    }
                    let next = (!reg.pending_cost_periods.is_empty())
                        .then(|| reg.pending_cost_periods.remove(0));
                    match next {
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
            // The summary is the sum of the daily rows, so the totals and the chart always agree.
            let periods = [period, CostPeriod::ThisMonth];
            let rows = store.daily_usage_of(periods.map(|p| p.since(now)), local_offset_at)?;
            if cancel_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let mut summaries = HashMap::new();
            let mut by_day = HashMap::new();
            for (period, rows) in periods.into_iter().zip(rows) {
                let first_day = period.since(now).map(local_day_of);
                summaries.insert(period, CostSummary::from_daily_rows(&rows));
                by_day.insert(
                    period,
                    UsageByDay::from_rows(&rows, first_day, local_day_of(now)),
                );
            }
            Ok::<_, shale_store::StoreError>(Some(CostSummaryCache {
                as_of: now,
                summaries,
                by_day,
            }))
        })
        .await;

        bridge.abort();

        if cancel.is_cancelled() {
            return;
        }
        match res {
            Ok(Ok(Some(cache))) => {
                self.cost_failure_notified.store(false, Ordering::Release);
                let update = cache.update_of(period);
                if let Ok(mut guard) = self.cost_cache.lock() {
                    *guard = Some(cache);
                }
                if let Some(update) = update {
                    self.emit_cost_update(update);
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                self.report_cost_summary_failure(&err);
                self.emit(CoreEvent::UsageByDayFailed { period });
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while computing cost summary");
                self.emit(CoreEvent::UsageByDayFailed { period });
            }
        }
    }

    /// Tells the user that usage totals and the budget check are not working.
    ///
    /// The summary is recomputed after every turn while it keeps failing, so only the
    /// first failure since the last success is shown.
    pub(super) fn report_cost_summary_failure(&self, err: &shale_store::StoreError) {
        tracing::warn!(error = %err, "failed to compute cost summary");
        if !self.cost_failure_notified.swap(true, Ordering::AcqRel) {
            self.notify(
                NotificationLevel::Error,
                "Usage & Cost Unavailable",
                format!("Could not compute usage totals, so budget limits are not checked: {err}"),
            );
        }
    }

    fn emit_cost_update(&self, update: CostUpdate) {
        let monthly = MonthlySpend::of(&update.monthly_summary);
        self.emit(CoreEvent::CostSummaryUpdated {
            period: update.period,
            summary: update.summary,
            monthly_summary: Some(update.monthly_summary),
        });
        for (period, usage) in update.days {
            self.emit(CoreEvent::UsageByDayUpdated { period, usage });
        }
        self.evaluate_monthly_spend_guardrail(monthly);
    }

    /// Evaluates current monthly spend against configured guardrail thresholds and
    /// emits a single [`CoreEvent::BudgetThresholdCrossed`] (plus notification toast)
    /// per upward threshold crossing (`warning_pct` / `100%`) per calendar month.
    pub(super) fn evaluate_monthly_spend_guardrail(&self, monthly: MonthlySpend) {
        let current_monthly_spend_usd = monthly.known_usd;
        let unknown = monthly.unknown_note();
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
            Some(status @ SpendStatus::SoftLimitReached) => {
                let threshold_pct = prefs.budget_warning_pct.round().clamp(1.0, 99.0) as u8;
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                if let Some(body) = format_budget_alert_message(
                    status,
                    current_monthly_spend_usd,
                    prefs.monthly_budget_usd,
                    &unknown,
                ) {
                    self.notify_app(
                        NotificationLevel::Warning,
                        format!("Monthly Spend Reached {threshold_pct}%"),
                        body,
                    );
                }
            }
            Some(status @ SpendStatus::HardLimitReached) => {
                self.emit(CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    threshold_pct: 100,
                    current_spend_usd: current_monthly_spend_usd,
                    budget_usd: prefs.monthly_budget_usd,
                });
                if let Some(body) = format_budget_alert_message(
                    status,
                    current_monthly_spend_usd,
                    prefs.monthly_budget_usd,
                    &unknown,
                ) {
                    self.notify_app(NotificationLevel::Error, "Monthly Spend Cap Reached", body);
                }
            }
            Some(SpendStatus::Ok) | None => {}
        }
    }

    pub(super) fn reevaluate_monthly_spend_guardrail_from_cache(&self) {
        if let Some(spend) = self.cached_monthly_spend() {
            self.evaluate_monthly_spend_guardrail(spend);
        }
    }

    /// Incrementally applies a single newly finished request's usage to the
    /// in-memory [`CostSummaryCache`] and emits [`CoreEvent::CostSummaryUpdated`]
    /// without acquiring the SQLite store lock. `requested_at` selects the periods the
    /// request belongs to; a time in the future selects today's. If `explicit_cost_usd` is
    /// absent, `pricing` decides the cost, and without that the rates at `requested_at`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_incremental_cost(
        self: &Arc<Self>,
        provider_kind: ProviderKind,
        model_id: &str,
        usage: TokenUsage,
        image_count: u64,
        explicit_cost_usd: Option<f64>,
        pricing: Option<ReplyPricing>,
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
        let priced_at = requested_at.min(Utc::now());
        let resolved_cost = usage
            .billed_cost_usd()
            .or_else(|| explicit_cost_usd.filter(|usd| usd.is_finite() && *usd >= 0.0))
            .or_else(|| match pricing {
                Some(pricing) => pricing.cost_usd(&usage, 1),
                None => estimate_cost_with_images_at(
                    provider_kind,
                    model_id,
                    &usage,
                    image_count,
                    priced_at,
                ),
            });

        let cached_update = self.cost_cache.lock().ok().and_then(|mut guard| {
            let cache = guard.as_mut()?;
            if !cache.covers_month_of(Utc::now())
                || !cache.summaries.contains_key(&active_period)
                || !cache.summaries.contains_key(&CostPeriod::ThisMonth)
            {
                return None;
            }
            let as_of = cache.as_of;
            for (&period, summary) in &mut cache.summaries {
                // A reply started just before midnight on the 1st belongs to the old month.
                if period
                    .since(as_of)
                    .is_none_or(|start| requested_at >= start)
                {
                    summary.add_entry(provider_kind, model_id, usage, resolved_cost);
                }
            }
            let today = local_day_of(Utc::now());
            for (&period, by_day) in &mut cache.by_day {
                if period
                    .since(as_of)
                    .is_none_or(|start| requested_at >= start)
                {
                    // The app may have stayed open past midnight.
                    by_day.set_today(today);
                    by_day.add(
                        local_day_of(requested_at),
                        provider_kind,
                        &UsageTotals::of_requests(1, usage, resolved_cost),
                    );
                }
            }
            cache.update_of(active_period)
        });

        if let Some(update) = cached_update {
            self.emit_cost_update(update);
        } else {
            self.emit_cost_summary_for_period(active_period).await;
        }
    }

    /// Incrementally records a completed/cancelled/errored assistant message's
    /// usage if present, doing zero work when there is none.
    pub(super) async fn record_message_cost(
        self: &Arc<Self>,
        message: &Message,
        run_usage: RunUsage,
    ) {
        match run_usage {
            RunUsage::Added(Some(added)) => {
                self.record_incremental_cost(
                    added.provider_kind,
                    &added.model_id,
                    added.usage,
                    added.generated_images,
                    added.cost_usd,
                    added.pricing,
                    added.occurred_at,
                )
                .await;
            }
            RunUsage::Added(None) => {}
            RunUsage::WholeMessage => {
                if let (Some(usage), Some(provider_kind), Some(model_id)) = (
                    message.usage,
                    message.provider_id,
                    message.model_id.as_deref(),
                ) {
                    // Price the whole message: a tool loop's usage covers several requests,
                    // which a cost estimated from `usage` alone would treat as one long prompt.
                    self.record_incremental_cost(
                        provider_kind,
                        model_id,
                        usage,
                        message.generated_image_count(),
                        message.estimated_cost_usd(),
                        message.pricing,
                        // The ledger does not keep a date in the future either.
                        message.created_at.min(Utc::now()),
                    )
                    .await;
                }
            }
        }
    }

    /// Records a request that has no persisted message of its own in the usage
    /// ledger, then folds it into the cached summaries.
    pub(super) async fn record_ledger_usage(self: &Arc<Self>, record: UsageRecord) {
        if record.model_id.is_empty() {
            return;
        }
        let store = Arc::clone(&self.store);
        let for_db = record.clone();
        match tokio::task::spawn_blocking(move || store.record_usage(&for_db)).await {
            Ok(Ok(())) => {
                self.record_incremental_cost(
                    record.provider_kind,
                    &record.model_id,
                    record.usage,
                    record.generated_images,
                    record.cost_usd,
                    record.pricing,
                    record.occurred_at,
                )
                .await;
            }
            Ok(Err(err)) => self.report_persistence_error("Failed to record usage", err),
            Err(err) => self.report_persistence_error("Usage recording task failed", err),
        }
    }

    /// Cost from provider-billed usage when reported, else from the provider's
    /// discovered pricing (e.g. OpenRouter's catalog), or `None` to price the
    /// tokens from the built-in table.
    pub(super) fn discovered_cost(
        &self,
        config: &ProviderConfig,
        provider: ProviderKind,
        model_id: &str,
        usage: &TokenUsage,
    ) -> Option<f64> {
        usage.billed_cost_usd().or_else(|| {
            self.cached_pricing(config, provider, model_id)
                .map(|pricing| pricing.estimate_cost_usd(usage))
        })
    }

    /// Cached spend for the current calendar month, or `None` when nothing is
    /// cached or the cache was computed before the month rolled over.
    pub(super) fn cached_monthly_spend(&self) -> Option<MonthlySpend> {
        let guard = self.cost_cache.lock().ok()?;
        let cache = guard.as_ref().filter(|c| c.covers_month_of(Utc::now()))?;
        cache
            .summaries
            .get(&CostPeriod::ThisMonth)
            .map(MonthlySpend::of)
    }
}

fn format_budget_alert_message(
    status: SpendStatus,
    current_monthly_spend_usd: f64,
    monthly_budget_usd: f64,
    unknown: &str,
) -> Option<String> {
    let spent = shale_core::format::usd(current_monthly_spend_usd);
    let budget = shale_core::format::usd(monthly_budget_usd);
    match status {
        SpendStatus::SoftLimitReached => {
            Some(format!("{spent} of {budget} monthly budget used.{unknown}"))
        }
        SpendStatus::HardLimitReached => Some(format!(
            "{spent} reached your {budget} monthly budget.{unknown}"
        )),
        SpendStatus::Ok => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_alert_message_preserves_sub_cent_precision() {
        let sub_cent_soft =
            format_budget_alert_message(SpendStatus::SoftLimitReached, 0.0041, 0.005, "")
                .expect("soft alert message");
        assert_eq!(sub_cent_soft, "$0.0041 of $0.0050 monthly budget used.");
        assert!(!sub_cent_soft.contains("$0.00 "));

        let near_cent_soft =
            format_budget_alert_message(SpendStatus::SoftLimitReached, 0.0083, 0.01, "")
                .expect("soft alert message");
        assert_eq!(near_cent_soft, "$0.0083 of $0.01 monthly budget used.");

        let sub_cent_hard =
            format_budget_alert_message(SpendStatus::HardLimitReached, 0.0045, 0.004, "")
                .expect("hard alert message");
        assert_eq!(
            sub_cent_hard,
            "$0.0045 reached your $0.0040 monthly budget."
        );
        assert!(!sub_cent_hard.contains("$0.00 "));
    }

    #[test]
    fn budget_alert_message_groups_thousands_and_keeps_unknown_note() {
        let soft = format_budget_alert_message(
            SpendStatus::SoftLimitReached,
            1234.56,
            2000.0,
            " (1 request unknown)",
        )
        .expect("soft alert message");
        assert_eq!(
            soft,
            "$1,234.56 of $2,000.00 monthly budget used. (1 request unknown)"
        );

        let hard = format_budget_alert_message(SpendStatus::HardLimitReached, 2000.0, 2000.0, "")
            .expect("hard alert message");
        assert_eq!(hard, "$2,000.00 reached your $2,000.00 monthly budget.");

        assert_eq!(
            format_budget_alert_message(SpendStatus::Ok, 1.0, 10.0, ""),
            None
        );
    }
}
