//! Cost over time in Settings > Usage & Cost: a bar chart and the same figures as text.

use std::sync::Arc;

use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::chart::BarChart;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Background, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div,
    pattern_slash, prelude::*, px, transparent_black,
};
use shale_core::usage_by_day::{ChartStep, CostKnowledge, UsageBucket, UsageChart, UsageTotals};
use shale_core::{AppCommand, CostPeriod};

use crate::theme::{ShalePalette, count_label, format_cost, format_number, tabular_mono_features};
use crate::views::ShaleRootView;

/// One bar, with its texts made once per frame because the chart reads them several times.
struct UsageBar {
    label: SharedString,
    title: SharedString,
    cost_text: SharedString,
    cost_usd: f64,
    has_usage: bool,
    has_unknown_cost: bool,
}

impl UsageBar {
    fn new(step: ChartStep, bucket: &UsageBucket) -> Self {
        Self {
            label: bucket.axis_label(step).into(),
            title: bucket.full_label(step).into(),
            cost_text: cost_text(&bucket.totals).into(),
            cost_usd: bucket.totals.cost_usd,
            has_usage: bucket.totals.request_count > 0,
            has_unknown_cost: bucket.totals.unpriced_requests > 0,
        }
    }
}

fn cost_text(totals: &UsageTotals) -> String {
    format_cost(
        totals.cost_usd,
        totals.request_count,
        totals.unpriced_requests,
    )
}

/// Cost in words, for screen readers.
fn spoken_cost(totals: &UsageTotals) -> String {
    match totals.cost_knowledge() {
        CostKnowledge::Known => cost_text(totals),
        CostKnowledge::Unknown => "unknown cost".to_owned(),
        CostKnowledge::AtLeast => format!(
            "at least {}, with unknown cost for {} of {}",
            crate::theme::format_usd(totals.cost_usd),
            format_number(totals.unpriced_requests),
            count_label(totals.request_count, "request", "requests"),
        ),
    }
}

/// Sentence that says what the chart shows as a whole.
fn chart_summary(chart: &UsageChart) -> String {
    let mut total = UsageTotals::default();
    for bucket in &chart.buckets {
        total.add(&bucket.totals);
    }
    let step = chart.step;
    let mut dated = chart.buckets.iter().filter(|b| !b.later_than_today);
    let range = match (dated.next(), dated.next_back()) {
        (Some(first), Some(last)) => {
            format!(", {} to {}", first.full_label(step), last.full_label(step))
        }
        (Some(only), None) => format!(", {}", only.full_label(step)),
        _ => String::new(),
    };
    let highest = chart
        .buckets
        .iter()
        .filter(|bucket| bucket.totals.cost_usd > 0.0)
        .max_by(|a, b| a.totals.cost_usd.total_cmp(&b.totals.cost_usd))
        .map(|bucket| {
            format!(
                " Highest: {}, {}.",
                bucket.full_label(step),
                spoken_cost(&bucket.totals)
            )
        })
        .unwrap_or_default();
    format!(
        "Cost per {}{range}. Total: {}.{highest}",
        step.noun(),
        spoken_cost(&total)
    )
}

/// Sentence with all figures of one bar.
fn bucket_sentence(step: ChartStep, bucket: &UsageBucket) -> String {
    let providers: Vec<String> = bucket
        .by_provider
        .iter()
        .map(|(kind, totals)| format!("{} {}", kind.display_name(), spoken_cost(totals)))
        .collect();
    format!(
        "{}: {}, {}, {}. {}.",
        bucket.full_label(step),
        spoken_cost(&bucket.totals),
        count_label(bucket.totals.request_count, "request", "requests"),
        count_label(bucket.totals.usage.total_tokens(), "token", "tokens"),
        providers.join("; "),
    )
}

/// Says how many requests are missing from the amounts, and how the chart marks them if it
/// `has_bars`.
fn unknown_cost_note(unpriced: u64, has_bars: bool) -> String {
    let (verb, be, their) = if unpriced == 1 {
        ("has", "is", "Its bar is")
    } else {
        ("have", "are", "Their bars are")
    };
    let marks = if has_bars {
        format!(" {their} striped and marked with a question mark.")
    } else {
        String::new()
    };
    format!(
        "{} {verb} no known price and {be} missing from the amounts.{marks}",
        count_label(unpriced, "request", "requests")
    )
}

/// Explains which entries the outer bars hold.
const fn range_note(period: CostPeriod) -> &'static str {
    match period {
        CostPeriod::Last7Days | CostPeriod::Last30Days => {
            "Days follow your time zone. The first day is partial, because the period starts at the current time of day."
        }
        CostPeriod::ThisMonth => {
            "Days follow your time zone. The month starts at 00:00 UTC, like the budget."
        }
        CostPeriod::AllTime => "Days follow your time zone.",
    }
}

impl ShaleRootView {
    /// Shows `period` on the Usage & Cost page and asks the engine for its figures.
    pub(super) fn request_cost_period(&mut self, period: CostPeriod, cx: &mut Context<Self>) {
        self.state.select_cost_period(period);
        self.emit_command(AppCommand::RequestCostSummary { period });
        cx.notify();
    }

    pub(super) fn render_usage_over_time(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let period = self.state.cost_period;
        let note = |text: String| {
            div()
                .text_size(px(11.5))
                .text_color(p.muted_foreground)
                .child(text)
        };
        let card = v_flex()
            .id("usage-over-time")
            .w_full()
            .p(px(14.))
            .gap(px(10.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border);

        let failure = self.state.usage_failures.contains(&period).then(|| {
            let message = "The usage of this period could not be read. The log says why.";
            h_flex()
                .id("usage-failure")
                .test_support()
                .role(gpui_kit::Role::Alert)
                .aria_label(message)
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(p.danger)
                        .child(message),
                )
                .child(
                    Button::new("usage-retry")
                        .xsmall()
                        .outline()
                        .flex_shrink_0()
                        .label("Try again")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_cost_period(period, cx);
                        })),
                )
        });
        let has_failed = failure.is_some();
        // An older chart stays visible below the message.
        let card = card.children(failure);

        let Some(chart) = self.state.usage_charts.get(&period).map(Arc::clone) else {
            return card
                .when(!has_failed, |this| {
                    this.child(note("Adding up daily usage…".into()))
                })
                .into_any_element();
        };
        if chart.buckets.iter().all(|b| b.totals.request_count == 0) {
            return card
                .child(note("No usage in this period.".into()))
                .into_any_element();
        }

        let table_open = self.state.usage_table_open;
        let unpriced = chart.buckets.iter().fold(0u64, |sum, b| {
            sum.saturating_add(b.totals.unpriced_requests)
        });
        let summary = chart_summary(&chart);
        let has_later_usage = chart.buckets.iter().any(|b| b.later_than_today);
        let has_known_spend = chart.buckets.iter().any(|b| b.totals.cost_usd > 0.0);

        card.child(
            h_flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(format!("Cost per {}", chart.step.noun())),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            Button::new("usage-table-toggle")
                                .xsmall()
                                .outline()
                                .label(if table_open {
                                    "Hide table"
                                } else {
                                    "Show as table"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.usage_table_open = !this.state.usage_table_open;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("usage-export-csv")
                                .xsmall()
                                .outline()
                                .label("Export CSV")
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.emit_command(AppCommand::ExportUsageCsv { period });
                                })),
                        ),
                ),
        )
        .child(if has_known_spend {
            render_chart(&chart, summary, period, p).into_any_element()
        } else {
            // Every bar would have no height, and the axis no scale.
            note("No request in this period has a known cost above $0.00.".into())
                .into_any_element()
        })
        .when(unpriced > 0, |this| {
            this.child(
                div()
                    .id("usage-unknown-cost-note")
                    .test_support()
                    .role(AccessRole::Group)
                    .aria_label("Requests with unknown cost")
                    .child(note(unknown_cost_note(unpriced, has_known_spend))),
            )
        })
        .when(has_later_usage, |this| {
            this.child(note(
                "“Later than today” holds requests made while the clock of this computer was ahead. They count in the totals."
                    .into(),
            ))
        })
        .child(note(range_note(period).into()))
        .when(table_open, |this| this.child(render_table(&chart, p, cx)))
        .into_any_element()
    }
}

fn render_chart(
    chart: &UsageChart,
    summary: String,
    period: CostPeriod,
    p: ShalePalette,
) -> impl IntoElement {
    let bars: Vec<UsageBar> = chart
        .buckets
        .iter()
        .map(|bucket| UsageBar::new(chart.step, bucket))
        .collect();
    let axis_labels = bars.len().min(6);
    div()
        .id("usage-chart")
        .test_support()
        .a11y_static_text(summary)
        .h(px(170.))
        .w_full()
        .child(
            BarChart::new(bars)
                .id(SharedString::from(format!(
                    "usage-chart-{}",
                    period.chip_label()
                )))
                // Settings render often, and spend figures should not move by themselves.
                .appear(false)
                .band(|bar: &UsageBar| bar.label.clone())
                .value(|bar| bar.cost_usd)
                .name("Cost")
                .tooltip_title(|bar| bar.title.clone())
                .tooltip_value(|bar, _| bar.cost_text.clone())
                .fill(move |bar, _, _, _| -> Background {
                    if bar.has_unknown_cost {
                        pattern_slash(p.primary, 2.0, 3.0)
                    } else if bar.has_usage {
                        p.primary.into()
                    } else {
                        transparent_black().into()
                    }
                })
                .label(|bar| if bar.has_unknown_cost { "?" } else { "" })
                .label_color(move |_| p.foreground)
                // A day whose whole cost is unknown still needs something to see.
                .min_length(4.)
                .value_axis(true)
                .value_tick_count(4)
                .value_tick_format(crate::theme::format_usd)
                .band_tick_count(axis_labels),
        )
}

/// The figures behind the chart as rows, newest first, without the bars that have no usage.
fn render_table(
    chart: &UsageChart,
    p: ShalePalette,
    cx: &mut Context<ShaleRootView>,
) -> impl IntoElement {
    let mono = cx.theme().mono_font_family.clone();
    let step = chart.step;
    v_flex()
        .id("usage-table")
        .test_support()
        .role(gpui_kit::Role::List)
        .aria_label(format!("Usage per {}, newest first", step.noun()))
        .w_full()
        .children(
            chart
                .buckets
                .iter()
                .rev()
                .filter(|bucket| bucket.totals.request_count > 0)
                .map(|bucket| {
                    let providers: Vec<String> = bucket
                        .by_provider
                        .iter()
                        .map(|(kind, totals)| {
                            format!("{} {}", kind.display_name(), cost_text(totals))
                        })
                        .collect();
                    let details = format!(
                        "{}, {} · {}",
                        count_label(bucket.totals.request_count, "request", "requests"),
                        count_label(bucket.totals.usage.total_tokens(), "token", "tokens"),
                        providers.join(", ")
                    );
                    let id = if bucket.later_than_today {
                        "usage-row-later".into()
                    } else {
                        SharedString::from(format!("usage-row-{}", bucket.start))
                    };
                    // Two lines, because one does not fit in the smallest window.
                    v_flex()
                        .id(id)
                        .test_support()
                        .role(gpui_kit::Role::ListItem)
                        .aria_label(bucket_sentence(step, bucket))
                        .w_full()
                        .py(px(6.))
                        .gap(px(2.))
                        .border_t_1()
                        .border_color(p.border_subtle)
                        .text_size(px(12.))
                        .text_color(p.muted_foreground)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .gap(px(10.))
                                .text_color(p.foreground)
                                .child(div().flex_1().min_w_0().child(bucket.full_label(step)))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .child(cost_text(&bucket.totals)),
                                ),
                        )
                        .child(div().w_full().child(details))
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_core::{ProviderKind, TokenUsage};

    fn totals(requests: u64, cost_usd: Option<f64>) -> UsageTotals {
        let usage = TokenUsage {
            input_tokens: 1_500,
            ..TokenUsage::default()
        };
        UsageTotals::of_requests(requests, usage, cost_usd)
    }

    #[test]
    fn text_form_names_unknown_cost_and_never_calls_it_zero() {
        let mut mixed = totals(1, Some(2.5));
        mixed.add(&totals(2, None));
        let bucket = |day: &str, totals: UsageTotals| UsageBucket {
            start: day.parse().unwrap(),
            later_than_today: false,
            totals,
            by_provider: vec![(ProviderKind::OpenAi, totals)],
        };
        let chart = UsageChart {
            step: ChartStep::Day,
            buckets: vec![
                bucket("2026-12-23", totals(2, None)),
                bucket("2026-12-24", mixed),
            ],
        };
        assert_eq!(
            bucket_sentence(chart.step, &chart.buckets[0]),
            "Wed, Dec 23, 2026: unknown cost, 2 requests, 1,500 tokens. OpenAI unknown cost."
        );
        assert_eq!(
            chart_summary(&chart),
            "Cost per day, Wed, Dec 23, 2026 to Thu, Dec 24, 2026. \
             Total: at least $2.50, with unknown cost for 4 of 5 requests. \
             Highest: Thu, Dec 24, 2026, at least $2.50, with unknown cost for 2 of 3 requests."
        );
        assert_eq!(
            UsageBar::new(chart.step, &chart.buckets[0]).cost_text,
            "Unknown"
        );
        assert_eq!(
            UsageBar::new(chart.step, &chart.buckets[1]).cost_text,
            "≥ $2.50"
        );
    }
    #[test]
    fn notes_and_sentences_use_the_singular_and_mention_bars_only_if_there_are_any() {
        assert_eq!(
            unknown_cost_note(1, true),
            "1 request has no known price and is missing from the amounts. \
             Its bar is striped and marked with a question mark."
        );
        assert_eq!(
            unknown_cost_note(1_200, false),
            "1,200 requests have no known price and are missing from the amounts."
        );
        let later = UsageBucket {
            start: "2027-12-24".parse().unwrap(),
            later_than_today: true,
            totals: totals(1, Some(2.0)),
            by_provider: vec![(ProviderKind::OpenAi, totals(1, Some(2.0)))],
        };
        assert_eq!(
            bucket_sentence(ChartStep::Day, &later),
            "Later than today: $2.00, 1 request, 1,500 tokens. OpenAI $2.00."
        );
    }
}
