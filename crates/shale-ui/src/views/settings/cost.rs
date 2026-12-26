//! Settings tab for usage, cost and budget.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px, relative,
};
use shale_core::usage_by_day::{CostKnowledge, UsageTotals};
use shale_core::{CostPeriod, ModelCostBreakdown, ProviderKind, TokenUsage};

use crate::state::format_model_count;
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, count_label, format_cost, format_number, format_usd,
    provider_dot, provider_dot_color, tabular_mono_features,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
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
        let total_cost_text = format_cost(
            total_cost,
            summary.total_requests,
            summary.unpriced_requests,
        );
        // Requests without a known price would pull the average down as if they were free.
        let priced_requests = summary
            .total_requests
            .saturating_sub(summary.unpriced_requests);
        let avg_per_req = if priced_requests > 0 {
            format_usd(total_cost / priced_requests as f64)
        } else {
            total_cost_text.clone()
        };
        let period = self.state.cost_period;
        let period_heading = period.heading();
        let ratings = self.state.displayed_ratings();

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
                    .a11y_radio(active)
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
                        this.request_cost_period(target_period, cx);
                    }))
                    .child(label)
            };

        let stat_tile = |id: &'static str, label: &'static str, value: String, sub: String| {
            v_flex()
                .id(id)
                .test_support()
                .a11y_static_text(format!("{label}: {value}"))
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
        let col_approval_w = px(112.);

        // Shows how many ratings stand behind the share, because "100%" of one reply
        // says little.
        let ratings_loaded = ratings.is_some();
        let ratings = ratings.unwrap_or_default();
        let approval_cell = |id: SharedString, name: &str, up: u64, rated: u64| {
            let (text, label) = if !ratings_loaded {
                (String::new(), format!("{name}: ratings not loaded yet"))
            } else if rated == 0 {
                ("–".to_owned(), format!("{name}: no rated replies"))
            } else {
                let pct = up as f64 * 100.0 / rated as f64;
                (
                    format!("{pct:.0}% ({}/{})", format_number(up), format_number(rated)),
                    format!("{name}: {pct:.0}% approval, {up} thumbs up of {rated} rated replies"),
                )
            };
            div()
                .id(id)
                .test_support()
                .a11y_static_text(label)
                .w(col_approval_w)
                .text_right()
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .whitespace_nowrap()
                .child(text)
        };

        // Per-model breakdown table inside horizontal-scroll wrapper so COST & SHARE never clip at 1024px/900px
        let mut table_inner = v_flex().w_full().min_w(px(632.)).child(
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
                        .w(col_approval_w)
                        .text_right()
                        .whitespace_nowrap()
                        .child("APPROVAL"),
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

        // A model can have ratings without usage: replies in an imported chat can be
        // rated, but were not paid for here.
        let has_unbilled_ratings = ratings.iter().any(|rated| {
            !summary.by_model.iter().any(|used| {
                used.provider_kind == rated.provider_kind && used.model_id == rated.model_id
            })
        });
        let listed = if has_unbilled_ratings {
            let mut copy = summary.clone();
            for rated in ratings {
                if !summary.by_model.iter().any(|used| {
                    used.provider_kind == rated.provider_kind && used.model_id == rated.model_id
                }) {
                    copy.by_model.push(ModelCostBreakdown {
                        provider_kind: rated.provider_kind,
                        model_id: rated.model_id.clone(),
                        request_count: 0,
                        unpriced_requests: 0,
                        usage: TokenUsage::default(),
                        cost_usd: 0.0,
                    });
                }
            }
            std::borrow::Cow::Owned(copy)
        } else {
            std::borrow::Cow::Borrowed(&summary)
        };
        let providers = listed.by_provider();
        // Approval of one model, or of all models of a provider.
        let approval_of = |kind: ProviderKind, model_id: Option<&str>| {
            let counted = || {
                ratings.iter().filter(move |r| {
                    r.provider_kind == kind && model_id.is_none_or(|id| r.model_id == id)
                })
            };
            let (id, name) = match model_id {
                Some(model_id) => (
                    format!("cost-approval-{}-{model_id}", kind.display_name()),
                    format!("{} {model_id}", kind.display_name()),
                ),
                None => (
                    format!("cost-approval-{}", kind.display_name()),
                    format!("All {} models", kind.display_name()),
                ),
            };
            approval_cell(
                SharedString::from(id),
                &name,
                counted().map(|r| r.up).sum(),
                counted().map(|r| r.rated()).sum(),
            )
            .text_color(p.muted_foreground)
            .into_any_element()
        };
        let max_share = providers
            .iter()
            .map(|r| r.totals.cost_usd)
            .fold(0.0_f64, f64::max)
            .max(0.0001);

        // Shared by the provider subtotals and the model rows below them.
        let usage_row =
            |name: AnyElement, kind: ProviderKind, totals: &UsageTotals, approval: AnyElement| {
                let is_unknown = totals.cost_knowledge() == CostKnowledge::Unknown;
                let share_text = if is_unknown {
                    "?".to_owned()
                } else if total_cost > 0.0 {
                    format!("{:.0}%", (totals.cost_usd / total_cost) * 100.0)
                } else {
                    "0%".to_owned()
                };
                let bar_ratio = if totals.cost_usd > 0.0 {
                    (totals.cost_usd / max_share).clamp(0.05, 1.0) as f32
                } else {
                    0.02
                };
                let dot_color = provider_dot_color(kind, p.is_dark);
                h_flex()
                    .h(px(38.))
                    .px(px(12.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .text_size(px(12.))
                    .child(
                        h_flex()
                            .w(col_model_w)
                            .gap(px(6.))
                            .items_center()
                            .min_w_0()
                            .child(name),
                    )
                    .child(
                        div()
                            .w(col_reqs_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.request_count)),
                    )
                    .child(
                        div()
                            .w(col_in_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.usage.input_tokens)),
                    )
                    .child(
                        div()
                            .w(col_out_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format_number(totals.usage.output_tokens)),
                    )
                    .child(
                        div()
                            .w(col_cost_w)
                            .text_right()
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .text_color(if is_unknown {
                                p.muted_foreground
                            } else if totals.cost_usd == 0.0 {
                                p.success
                            } else {
                                p.foreground
                            })
                            .child(format_cost(
                                totals.cost_usd,
                                totals.request_count,
                                totals.unpriced_requests,
                            )),
                    )
                    .child(approval)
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
                                    .child(share_text),
                            ),
                    )
            };

        for provider in &providers {
            let kind = provider.provider_kind;
            let totals = &provider.totals;
            let collapsed = self.state.collapsed_usage_providers.contains(&kind);
            let id = SharedString::from(format!("usage-provider-{}", kind.display_name()));
            let focus = keyed_focus_handle(SharedString::from(format!("focus-{id}")), window, cx);
            let name = h_flex()
                .gap(px(6.))
                .items_center()
                .min_w_0()
                .child(
                    Icon::new(if collapsed {
                        IconName::ChevronRight
                    } else {
                        IconName::ChevronDown
                    })
                    .xsmall()
                    .flex_shrink_0()
                    .text_color(p.tertiary),
                )
                .child(provider_dot(kind, cx))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .child(kind.display_name()),
                );
            table_inner = table_inner.child(
                usage_row(
                    name.into_any_element(),
                    kind,
                    totals,
                    approval_of(kind, None),
                )
                .id(id)
                .test_support()
                .role(gpui_kit::Role::Button)
                .aria_expanded(!collapsed)
                .aria_label(format!(
                    "{} subtotal: {}, {}, {}",
                    kind.display_name(),
                    format_cost(
                        totals.cost_usd,
                        totals.request_count,
                        totals.unpriced_requests
                    ),
                    count_label(totals.request_count, "request", "requests"),
                    format_model_count(provider.models.len()),
                ))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .shale_focus_ring(p)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let collapsed = &mut this.state.collapsed_usage_providers;
                    if !collapsed.remove(&kind) {
                        collapsed.insert(kind);
                    }
                    cx.notify();
                })),
            );
            if collapsed {
                continue;
            }
            for model in &provider.models {
                let name = div()
                    .flex_1()
                    .min_w_0()
                    .pl(px(18.))
                    .truncate()
                    .text_color(p.muted_foreground)
                    .child(model.model_id.clone());
                table_inner = table_inner.child(
                    usage_row(
                        name.into_any_element(),
                        kind,
                        &model.totals(),
                        approval_of(kind, Some(&model.model_id)),
                    )
                    .id(SharedString::from(format!(
                        "usage-model-{}-{}",
                        kind.display_name(),
                        model.model_id
                    )))
                    .test_support(),
                );
            }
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
                        .child(total_cost_text.clone()),
                )
                .child(approval_cell(
                    "cost-approval-total".into(),
                    "All models",
                    ratings.iter().map(|r| r.up).sum(),
                    ratings.iter().map(|r| r.rated()).sum(),
                ))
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
            .role(AccessRole::Group)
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
                        "Usage & cost",
                        "Local token accounting and USD cost estimates by day, provider, and model.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .id("settings-cost-period")
                            .role(AccessRole::RadioGroup)
                            .aria_label("Cost period")
                            .h(px(28.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .flex_shrink_0()
                            .child(period_btn(CostPeriod::Last7Days, window, cx))
                            .child(period_btn(CostPeriod::Last30Days, window, cx))
                            .child(period_btn(CostPeriod::ThisMonth, window, cx))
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
                        total_cost_text,
                        format!("Budget: {}/mo", format_usd(self.state.monthly_budget_usd)),
                    ))
                    .child(stat_tile(
                        "cost-tokens-value",
                        "Total tokens",
                        format_number(total_tokens),
                        count_label(summary.total_requests, "request", "requests"),
                    ))
                    .child(stat_tile(
                        "cost-avg-value",
                        "Avg / request",
                        avg_per_req,
                        "Local models billed at $0.00".into(),
                    )),
            )
            .child(self.render_usage_over_time(p, cx))
            .child({
                let warning_pct = self.state.budget_warning_pct;
                let confirm_over = self.state.confirm_over_budget_send;
                let thresh_btn = |pct: f64, id: &'static str, cx: &mut Context<Self>| {
                    let active = (warning_pct - pct).abs() < 0.5;
                    let btn = Button::new(id).xsmall().label(format!("{}%", pct as u32));
                    let btn = if active { btn.primary() } else { btn.outline() }
                        .role(AccessRole::RadioButton)
                        .toggled(active);
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.state.budget_warning_pct = pct;
                        this.persist_budget();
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
                                            .child("Monthly spend guardrail (USD)"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Drives the sidebar spend meter and 80%/100% threshold alerts.",
                                            ),
                                    )
                                    .when_some(
                                        shale_core::unknown_cost_note(
                                            self.state.monthly_unknown_costs(),
                                        ),
                                        |this, note| {
                                            this.child(
                                                div()
                                                    .id("cost-budget-unknown-note")
                                                    .test_support()
                                                    .a11y_static_text(note.clone())
                                                    .text_size(px(11.5))
                                                    .text_color(p.warning)
                                                    .child(note),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(
                                        div().w(px(104.)).child(
                                            Input::new(self.monthly_budget_input())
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
                                                let raw = this
                                                    .monthly_budget_input
                                                    .as_ref()
                                                    .map(|input| input.read(cx).value())
                                                    .unwrap_or_default();
                                                if let Ok(parsed) = raw.trim().parse::<f64>()
                                                    && parsed.is_finite()
                                                    && parsed >= 0.0
                                                {
                                                    this.state.monthly_budget_usd = parsed;
                                                    this.state.budget_awaiting_confirmation =
                                                        Some(parsed);
                                                    this.persist_budget();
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
                                    .id("settings-cost-threshold")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label("Warning alert threshold")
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
                                    .accessibility_label("Confirm sends over monthly budget")
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.confirm_over_budget_send = *checked;
                                        if !*checked {
                                            this.state.clear_over_budget_confirms();
                                        }
                                        this.persist_budget();
                                        cx.notify();
                                    })),
                            ),
                    )
            })
            .child(table)
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child(
                        "Approval is the share of thumbs up among the replies you rated, by the \
                         date of the reply. Ratings stay on this computer and are never sent to a \
                         provider.",
                    ),
            )
    }
}
