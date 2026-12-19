//! Settings → Usage & Cost tab (KPI cards, daily spend chart, monthly budget, and model breakdown).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, relative,
};
use shale_core::{AppCommand, CostPeriod, NotificationLevel};

use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, format_number, format_usd, provider_dot,
    provider_dot_color, tabular_mono_features,
};
use crate::views::{ShaleRootView, keyed_focus_handle};

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_usage_cost(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let vw: f32 = window.viewport_size().width.into();
        let compact_table = vw < 1180.0;

        let summary = self.state.displayed_cost_summary();
        let total_cost = summary.total_cost_usd;
        let total_tokens = summary.total_usage.total_tokens();
        let avg_per_req = if summary.total_requests > 0 {
            total_cost / summary.total_requests as f64
        } else {
            0.0
        };
        let period = self.state.cost_period;
        let period_heading = period.heading();

        let period_btn =
            |target_period: CostPeriod, window: &mut Window, cx: &mut Context<Self>| {
                let label = target_period.chip_label();
                let active = period == target_period;
                let chip_focus = keyed_focus_handle(
                    SharedString::from(format!("focus-cost-period-{label}")),
                    window,
                    cx,
                );
                div()
                    .id(SharedString::from(format!("cost-period-{label}")))
                    .test_support()
                    .aria_label(format!("Cost period {label}"))
                    .track_focus(&chip_focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .cursor_pointer()
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(if active {
                        p.input_border
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .when(active, |this| {
                        this.bg(p.background)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |this| this.text_color(p.muted_foreground))
                    .shale_focus_ring(p)
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.select_cost_period(target_period);
                        this.emit_command(AppCommand::RequestCostSummary {
                            period: target_period,
                        });
                        cx.notify();
                    }))
                    .child(label)
            };

        let stat_tile = |id: &'static str, label: &'static str, value: String, sub: String| {
            v_flex()
                .id(id)
                .test_support()
                .aria_label(format!("{label}: {value}"))
                .flex_1()
                .min_w(px(150.))
                .p(px(14.))
                .gap(px(5.))
                .rounded(px(8.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .whitespace_nowrap()
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(22.))
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .whitespace_nowrap()
                        .child(value),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .truncate()
                        .child(sub),
                )
        };

        let col_model_w = if compact_table { px(142.) } else { px(208.) };
        let col_reqs_w = if compact_table { px(48.) } else { px(64.) };
        let col_in_w = if compact_table { px(78.) } else { px(102.) };
        let col_out_w = if compact_table { px(78.) } else { px(102.) };
        let col_cost_w = if compact_table { px(64.) } else { px(78.) };

        // Per-model breakdown table inside horizontal-scroll wrapper so COST & SHARE never clip at 1024px/900px
        let mut table_inner = v_flex().w_full().min_w(px(520.)).child(
            h_flex()
                .h(px(34.))
                .px(px(12.))
                .bg(p.muted)
                .border_b_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .child(div().w(col_model_w).whitespace_nowrap().child("MODEL"))
                .child(
                    div()
                        .w(col_reqs_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("REQS"),
                )
                .child(
                    div()
                        .w(col_in_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("INPUT"),
                )
                .child(
                    div()
                        .w(col_out_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("OUTPUT"),
                )
                .child(
                    div()
                        .w(col_cost_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("COST"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(88.))
                        .pl(px(12.))
                        .whitespace_nowrap()
                        .child("SHARE"),
                ),
        );

        let max_share = summary
            .by_model
            .iter()
            .map(|r| r.cost_usd)
            .fold(0.0_f64, f64::max)
            .max(0.0001);

        for (idx, row) in summary.by_model.iter().enumerate() {
            let share_pct = if total_cost > 0.0 {
                (row.cost_usd / total_cost) * 100.0
            } else {
                0.0
            };
            let bar_ratio = if row.cost_usd > 0.0 {
                (row.cost_usd / max_share).clamp(0.05, 1.0) as f32
            } else {
                0.02
            };
            let dot_color = provider_dot_color(row.provider_kind, p.is_dark);

            table_inner = table_inner.child(
                h_flex()
                    .h(px(38.))
                    .px(px(12.))
                    .when(idx > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .items_center()
                    .text_size(px(12.))
                    .child(
                        h_flex()
                            .w(col_model_w)
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(provider_dot(row.provider_kind, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(row.model_id.clone()),
                            ),
                    )
                    .child(
                        div()
                            .w(col_reqs_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(row.request_count)),
                    )
                    .child(
                        div()
                            .w(col_in_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(row.usage.input_tokens)),
                    )
                    .child(
                        div()
                            .w(col_out_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(row.usage.output_tokens)),
                    )
                    .child(
                        div()
                            .w(col_cost_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .text_color(if row.cost_usd == 0.0 {
                                p.success
                            } else {
                                p.foreground
                            })
                            .child(format_usd(row.cost_usd)),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(88.))
                            .pl(px(12.))
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(6.))
                                    .rounded_full()
                                    .bg(p.border_subtle)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(bar_ratio))
                                            .rounded_full()
                                            .bg(dot_color.opacity(0.85)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(34.))
                                    .text_right()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child(format!("{share_pct:.0}%")),
                            ),
                    ),
            );
        }

        // Total footer row
        table_inner = table_inner.child(
            h_flex()
                .h(px(38.))
                .px(px(12.))
                .bg(p.muted)
                .border_t_1()
                .border_color(p.border)
                .items_center()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.foreground)
                .child(div().w(col_model_w).whitespace_nowrap().child("Total"))
                .child(
                    div()
                        .w(col_reqs_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_requests)),
                )
                .child(
                    div()
                        .w(col_in_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_usage.input_tokens)),
                )
                .child(
                    div()
                        .w(col_out_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_number(summary.total_usage.output_tokens)),
                )
                .child(
                    div()
                        .w(col_cost_w)
                        .text_right()
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .whitespace_nowrap()
                        .child(format_usd(total_cost)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(88.))
                        .pl(px(12.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.tertiary)
                        .truncate()
                        .child(format!(
                            "{} cached saved",
                            format_number(summary.total_usage.cached_tokens)
                        )),
                ),
        );

        let table = div()
            .id("usage-cost-table-scroll")
            .w_full()
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .overflow_x_scroll()
            .child(table_inner);

        v_flex()
            .id("settings-usage-cost")
            .test_support()
            .aria_label("Usage and cost dashboard")
            .w_full()
            .gap(px(18.))
            .child(
                h_flex()
                    .items_end()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(settings_page_heading(
                        "Usage & Cost",
                        "Local token accounting and per-model USD cost estimates across all providers.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .h(px(28.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .flex_shrink_0()
                            .child(period_btn(CostPeriod::Last7Days, window, cx))
                            .child(period_btn(CostPeriod::Last30Days, window, cx))
                            .child(period_btn(CostPeriod::AllTime, window, cx)),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(stat_tile(
                        "cost-total-value",
                        period_heading,
                        format_usd(total_cost),
                        format!("Budget: {}/mo", format_usd(self.state.monthly_budget_usd)),
                    ))
                    .child(stat_tile(
                        "cost-tokens-value",
                        "Total tokens",
                        format_number(total_tokens),
                        format!("{} requests", format_number(summary.total_requests)),
                    ))
                    .child(stat_tile(
                        "cost-avg-value",
                        "Avg / request",
                        format_usd(avg_per_req),
                        "Local models billed at $0.00".into(),
                    )),
            )
            .child({
                let warning_pct = self.state.budget_warning_pct;
                let confirm_over = self.state.confirm_over_budget_send;
                let thresh_btn = |pct: f64, id: &'static str, cx: &mut Context<Self>| {
                    let active = (warning_pct - pct).abs() < 0.5;
                    let btn = Button::new(id).xsmall().label(format!("{}%", pct as u32));
                    let btn = if active { btn.primary() } else { btn.outline() };
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.state.budget_warning_pct = pct;
                        this.emit_command(AppCommand::UpdateMonthlyBudget {
                            monthly_budget_usd: this.state.monthly_budget_usd,
                            warning_pct: Some(pct),
                            confirm_over_budget: Some(this.state.confirm_over_budget_send),
                        });
                        cx.notify();
                    }))
                };

                v_flex()
                    .p(px(12.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("Monthly Spend Guardrail (USD)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Drives the sidebar spend meter and 80%/100% threshold alerts.",
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        div().w(px(104.)).child(
                                            Input::new(&self.monthly_budget_input)
                                                .id("cost-monthly-budget-input")
                                                .small()
                                                .aria_label("Monthly budget in USD"),
                                        ),
                                    )
                                    .child(
                                        Button::new("cost-monthly-budget-save")
                                            .outline()
                                            .xsmall()
                                            .label("Save budget")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let raw =
                                                    this.monthly_budget_input.read(cx).value();
                                                if let Ok(parsed) = raw.trim().parse::<f64>()
                                                    && parsed.is_finite()
                                                    && parsed >= 0.0
                                                {
                                                    this.state.monthly_budget_usd = parsed;
                                                    this.emit_command(
                                                        AppCommand::UpdateMonthlyBudget {
                                                            monthly_budget_usd: parsed,
                                                            warning_pct: Some(
                                                                this.state.budget_warning_pct,
                                                            ),
                                                            confirm_over_budget: Some(
                                                                this.state.confirm_over_budget_send,
                                                            ),
                                                        },
                                                    );
                                                    this.state.push_notification(
                                                        NotificationLevel::Success,
                                                        "Budget updated",
                                                        format!(
                                                            "Monthly budget set to {}",
                                                            format_usd(parsed)
                                                        ),
                                                    );
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .child(div().h(px(1.)).bg(p.border_subtle))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .flex_wrap()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Warning alert threshold"),
                            )
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .child(thresh_btn(75.0, "cost-threshold-75", cx))
                                    .child(thresh_btn(80.0, "cost-threshold-80", cx))
                                    .child(thresh_btn(90.0, "cost-threshold-90", cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Confirm sends over monthly budget"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Ask for confirmation before sending once monthly spend reaches 100%.",
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("cost-confirm-over-budget-switch")
                                    .small()
                                    .checked(confirm_over)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.confirm_over_budget_send = *checked;
                                        if !*checked {
                                            this.state.pending_over_budget_confirm = false;
                                            this.state.pending_arena_over_budget_confirm = false;
                                        }
                                        this.emit_command(AppCommand::UpdateMonthlyBudget {
                                            monthly_budget_usd: this.state.monthly_budget_usd,
                                            warning_pct: Some(this.state.budget_warning_pct),
                                            confirm_over_budget: Some(*checked),
                                        });
                                        cx.notify();
                                    })),
                            ),
                    )
            })
            .child(table)
    }
}
