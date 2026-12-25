//! Right 320px collapsible Inspector with Model Parameters, Session Usage, Knowledge, MCP Servers, and Branch Map.

use std::ops::Range;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::{Disableable as _, ScrollBounce, TestTextExt as _, spring};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::scroll::{ScrollableElement as _, Scrollbar};
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Pixels, ScrollStrategy, SharedString, Styled as _, Window, div, prelude::*,
    px, relative, uniform_list,
};
use shale_core::{AppCommand, BranchMapRow, McpServerStatus, ReasoningEffort, Role};

use crate::motion::{INSPECTOR_COLLAPSED_WIDTH, INSPECTOR_EXPANDED_WIDTH, panel_spring};
use crate::state::{AppMode, DeleteTarget, SettingsTab, ShaleUiState, format_branch_preview};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, count_label, format_known_usd, format_number,
    tabular_mono_features, text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::{MIN_POINTER_TARGET, REASONING_LEVEL_HINT, ShaleRootView, keyed_focus_handle};

use super::root_keyboard::{arrow_key_step, wrapping_step};

/// Segments of the reasoning-effort control, in display order.
const EFFORT_OPTIONS: [(&str, Option<ReasoningEffort>); 4] = [
    ("Off", None),
    ("Low", Some(ReasoningEffort::Low)),
    ("Med", Some(ReasoningEffort::Medium)),
    ("High", Some(ReasoningEffort::High)),
];

impl ShaleRootView {
    fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>, cx: &mut Context<Self>) {
        self.state.model_params.reasoning_effort = effort;
        self.commit_sampling_choice();
        self.persist_preferences();
        cx.notify();
    }

    pub(crate) fn render_inspector(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let collapsed = self.effective_inspector_collapsed(window);
        let reduced_motion = self.is_reduced_motion(cx);
        let target_width = if collapsed {
            INSPECTOR_COLLAPSED_WIDTH
        } else {
            INSPECTOR_EXPANDED_WIDTH
        };
        let inspector_width = spring(
            "shale-inspector-width",
            target_width,
            panel_spring(reduced_motion),
            window,
            cx,
        )
        .clamp(INSPECTOR_COLLAPSED_WIDTH, INSPECTOR_EXPANDED_WIDTH);

        if collapsed {
            if inspector_width < 1.0 {
                return div()
                    .id("shale-inspector-collapsed")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("Inspector collapsed")
                    .into_any_element();
            }
            let p = ShalePalette::from_app(cx);
            return div()
                .id("shale-inspector-collapsed")
                .role(AccessRole::Group)
                .test_support()
                .aria_label("Inspector collapsed")
                .w(px(inspector_width))
                .h_full()
                .flex_shrink_0()
                .overflow_hidden()
                .bg(p.surface)
                .border_l_1()
                .border_color(p.border)
                .into_any_element();
        }

        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let compact = self.state.compact_density;
        let sec_py = if compact { px(6.) } else { px(10.) };
        let sec_gap = if compact { px(4.) } else { px(6.) };

        let temp = self.state.model_params.temperature.unwrap_or(0.7);
        let top_p = self.state.model_params.top_p;
        let effort = self.state.model_params.reasoning_effort;
        let system_prompt = self
            .state
            .model_params
            .system_prompt
            .as_deref()
            .unwrap_or("Default assistant system prompt.");

        let section_header = |title: &'static str, right: Option<String>| {
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .pb(px(3.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.tertiary)
                        .whitespace_nowrap()
                        .child(title),
                )
                .when_some(right, |this, r| {
                    this.child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .child(r),
                    )
                })
        };

        // 1. Model Parameters
        let effort_focus = EFFORT_OPTIONS.map(|(label, _)| {
            keyed_focus_handle(
                gpui_kit::SharedString::from(format!("focus-effort-{label}")),
                window,
                cx,
            )
        });
        let effort_btn = |option_idx: usize, cx: &mut Context<Self>| {
            let (label, target) = EFFORT_OPTIONS[option_idx];
            let active = effort == target;
            let sibling_focus = effort_focus.clone();
            div()
                .id(gpui_kit::SharedString::from(format!("effort-{label}")))
                .a11y_radio(active)
                .test_support()
                .aria_label(format!("Reasoning effort {label}"))
                .track_focus(&effort_focus[option_idx])
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .flex_1()
                .h(px(20.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .whitespace_nowrap()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .border_1()
                .when(active, |this| {
                    this.bg(p.background)
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                })
                .when(!active, |this| {
                    this.border_color(gpui_kit::transparent_black())
                        .text_color(p.muted_foreground)
                        .hover(|s| s.text_color(p.foreground))
                })
                .shale_focus_ring(p)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_reasoning_effort(target, cx);
                }))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    let Some(step) = arrow_key_step(event) else {
                        return;
                    };
                    let next = wrapping_step(option_idx, step, EFFORT_OPTIONS.len());
                    this.set_reasoning_effort(EFFORT_OPTIONS[next].1, cx);
                    sibling_focus[next].focus(window, cx);
                    cx.stop_propagation();
                }))
                .child(label)
        };

        let params_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(sec_gap)
            .border_b_1()
            .border_color(p.border_subtle)
            .child(section_header("MODEL PARAMETERS", None))
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child("Temperature"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .whitespace_nowrap()
                                    .child(format!("{temp:.2}")),
                            ),
                    )
                    .child(
                        Slider::new(&self.temp_slider)
                            .horizontal()
                            .accessibility_label("Temperature"),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child("Top-p"),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .when(top_p.is_some(), |this| {
                                        this.child(
                                            Button::new("inspector-top-p-off")
                                                .ghost()
                                                .xsmall()
                                                .label("Turn off")
                                                .accessibility_label("Turn off top-p")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.change_preference(
                                                        shale_core::PreferenceChange::TopP(None),
                                                        cx,
                                                    );
                                                    this.sync_model_param_widgets(window, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .id("inspector-top-p-value")
                                            .test_support()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.foreground)
                                            .whitespace_nowrap()
                                            .child(top_p.map_or_else(
                                                || "Off".to_owned(),
                                                |value| format!("{value:.2}"),
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        Slider::new(&self.top_p_slider)
                            .horizontal()
                            .accessibility_label("Top-p"),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Max tokens"),
                    )
                    .child(
                        div().w(px(150.)).child(
                            Input::new(self.max_tokens_input())
                                .id("inspector-max-tokens")
                                .small()
                                .aria_label("Max output tokens"),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("inspector-reasoning-label")
                            .test_support()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .tooltip(text_tooltip(REASONING_LEVEL_HINT))
                            .child("Reasoning"),
                    )
                    .child(
                        h_flex()
                            .id("inspector-reasoning-effort")
                            .role(AccessRole::RadioGroup)
                            .aria_label("Reasoning effort")
                            .aria_description(REASONING_LEVEL_HINT)
                            .w(px(184.))
                            .h(px(24.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .children((0..EFFORT_OPTIONS.len()).map(|idx| effort_btn(idx, cx))),
                    ),
            )
            .child({
                let (scope_label, is_custom_override) = self.state.system_prompt_scope_label();
                let sys_open = self.state.inspector_system_prompt_open;
                v_flex()
                    .w_full()
                    .rounded(px(6.))
                    .bg(p.muted)
                    .border_1()
                    .border_color(if sys_open { p.primary } else { p.border_subtle })
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .id("inspector-system-prompt-toggle")
                            .role(AccessRole::Button)
                            .aria_expanded(sys_open)
                            .test_support()
                            .aria_label("Toggle inline system prompt editor")
                            .cursor_pointer()
                            .tab_index(0)
                            .shale_focus_ring(p)
                            .min_h(px(26.))
                            .px(px(8.))
                            .py(px(3.))
                            .items_center()
                            .gap(px(6.))
                            .hover(|s| s.bg(p.sidebar_hover))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_system_prompt_editor(window, cx);
                            }))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child("System:"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(p.muted_foreground)
                                    .child(system_prompt.to_owned()),
                            )
                            .child(
                                Icon::new(if sys_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .flex_shrink_0()
                                .text_color(p.tertiary),
                            ),
                    )
                    .when(sys_open, |this| {
                        this.child(
                            v_flex()
                                .id("inspector-system-prompt-editor")
                                .role(AccessRole::Group)
                                .test_support()
                                .aria_label("Inline system prompt editor")
                                .w_full()
                                .px(px(8.))
                                .pb(px(8.))
                                .pt(px(4.))
                                .gap(px(6.))
                                .border_t_1()
                                .border_color(p.border_subtle)
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .px(px(6.))
                                                .py(px(2.))
                                                .rounded(px(4.))
                                                .bg(if is_custom_override {
                                                    p.primary.opacity(0.12)
                                                } else {
                                                    p.surface
                                                })
                                                .border_1()
                                                .border_color(if is_custom_override {
                                                    p.primary
                                                } else {
                                                    p.border_subtle
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_custom_override {
                                                    p.primary_on_tint
                                                } else {
                                                    p.muted_foreground
                                                })
                                                .truncate()
                                                .child(scope_label),
                                        ),
                                )
                                .child(
                                    Textarea::new(self.inspector_system_prompt_input())
                                        .aria_label("System prompt for this chat"),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(6.))
                                        .child(
                                            Button::new("inspector-system-prompt-reset")
                                                .ghost()
                                                .xsmall()
                                                .label("Reset to preset")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.reset_system_prompt_to_preset(window, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("inspector-system-prompt-save-preset")
                                                .outline()
                                                .xsmall()
                                                .label("Save as new preset")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.save_system_prompt_as_new_preset(
                                                        window, cx,
                                                    );
                                                })),
                                        ),
                                ),
                        )
                    })
            });

        let params_section = params_section.children(self.render_folder_setup_details(cx));

        // 2. Context Budget & Session Usage
        let next_budget = self.composer_turn.estimate.budget;
        let next_context_known = self.composer_turn.estimate.context_window_known;
        let next_ctx_pct = next_budget.utilization_pct;
        let next_bar_ratio = if next_context_known {
            (next_ctx_pct / 100.0).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let next_bar_color = if !next_context_known {
            p.muted_foreground
        } else {
            match next_budget.status {
                shale_core::BudgetStatus::Healthy => p.primary,
                shale_core::BudgetStatus::Warning => p.warning,
                shale_core::BudgetStatus::Critical => p.danger,
            }
        };
        let has_branch_messages = self
            .state
            .active_tree
            .as_ref()
            .and_then(|t| t.conversation().active_leaf)
            .is_some();

        let (usage, session_cost) = self.state.active_path_usage_and_cost();
        let cached_in = usage.cached_tokens.min(usage.input_tokens);
        let uncached_in = usage.input_tokens.saturating_sub(cached_in);
        let output_tok = usage.output_tokens;
        let total_tokens = uncached_in + cached_in + output_tok;
        let session_cost_label =
            format_known_usd(session_cost, self.state.active_path_unknown_costs() as u64);
        let bar_denom = total_tokens.max(1) as f32;
        let in_ratio = (uncached_in as f32 / bar_denom).clamp(0.0, 1.0);
        let cache_ratio = (cached_in as f32 / bar_denom).clamp(0.0, 1.0);
        let out_ratio = (output_tok as f32 / bar_denom).clamp(0.0, 1.0);

        let usage_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(if compact { px(4.) } else { px(6.) })
            .border_b_1()
            .border_color(p.border_subtle)
            .child(section_header(
                "NEXT-TURN CONTEXT",
                Some(if next_context_known {
                    format!(
                        "{next_ctx_pct:.0}% of {}k",
                        (next_budget.limit_tokens / 1000).max(1)
                    )
                } else {
                    "Unknown window".to_owned()
                }),
            ))
            .child(
                v_flex()
                    .id("inspector-context-budget")
                    .test_support()
                    .a11y_static_text(if next_context_known {
                        format!(
                            "Next-turn context fill {:.0}% ({} / {} tokens, {})",
                            next_ctx_pct,
                            format_number(next_budget.used_tokens as u64),
                            format_number(next_budget.limit_tokens as u64),
                            ShaleUiState::budget_status_label(next_budget.status),
                        )
                    } else {
                        format!(
                            "Next-turn context {} tokens (context window unknown)",
                            format_number(next_budget.used_tokens as u64),
                        )
                    })
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(
                                        if next_budget.status == shale_core::BudgetStatus::Healthy {
                                            p.foreground
                                        } else {
                                            next_bar_color
                                        },
                                    )
                                    .whitespace_nowrap()
                                    .child(if next_context_known {
                                        format!(
                                            "{} / {} tok",
                                            format_number(next_budget.used_tokens as u64),
                                            format_number(next_budget.limit_tokens as u64),
                                        )
                                    } else {
                                        format!(
                                            "{} / ? tok",
                                            format_number(next_budget.used_tokens as u64),
                                        )
                                    }),
                            )
                            .when(has_branch_messages, |this| {
                                let compacting = self.state.compaction_in_progress;
                                this.child(
                                    Button::new("inspector-compact-branch-btn")
                                        .ghost()
                                        .xsmall()
                                        .label(if compacting {
                                            "Compacting…"
                                        } else {
                                            "Compact"
                                        })
                                        .disabled(compacting || self.state.is_streaming())
                                        .tooltip(
                                            "Summarize & compact active branch non-destructively",
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.compact_active_branch(window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(4.))
                            .rounded_full()
                            .bg(p.border_subtle)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(next_bar_ratio))
                                    .bg(next_bar_color),
                            ),
                    ),
            )
            .child(section_header("SESSION USAGE", Some("Cumulative".into())))
            .child(
                h_flex()
                    .items_baseline()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(17.))
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(format!("{} tok", format_number(total_tokens))),
                    )
                    .child(
                        div()
                            .id("inspector-session-cost")
                            .test_support()
                            .a11y_static_text(format!("Session cost {session_cost_label}"))
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(session_cost_label),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(p.border_subtle)
                    .overflow_hidden()
                    .child(div().h_full().w(relative(in_ratio)).bg(p.primary))
                    .child(div().h_full().w(relative(cache_ratio)).bg(p.success))
                    .child(div().h_full().w(relative(out_ratio)).bg(p.info)),
            )
            .child(
                v_flex()
                    .gap(px(2.))
                    .child(usage_legend_row(
                        "Uncached input",
                        format_number(uncached_in),
                        p.primary,
                        p,
                        mono.clone(),
                    ))
                    .child(usage_legend_row(
                        "Cached input",
                        format_number(cached_in),
                        p.success,
                        p,
                        mono.clone(),
                    ))
                    .child(usage_legend_row(
                        "Output",
                        format_number(output_tok),
                        p.info,
                        p,
                        mono.clone(),
                    )),
            );

        // 3. Local Knowledge Folders
        let total_files: usize = self
            .state
            .active_knowledge_folders()
            .map(|f| f.indexed_files)
            .sum();
        let mut knowledge_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(px(4.))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(section_header(
                "LOCAL KNOWLEDGE",
                (!self.state.knowledge_folders.is_empty())
                    .then(|| count_label(total_files as u64, "file", "files")),
            ));
        if self.state.knowledge_folders.is_empty() {
            knowledge_section = knowledge_section.child(
                v_flex()
                    .id("inspector-knowledge-empty-state")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("No folders. Add one in Settings → Data")
                    .w_full()
                    .min_w_0()
                    .gap(px(2.))
                    .items_start()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(p.tertiary)
                            .child("No folders."),
                    )
                    .child(
                        Button::new("inspector-open-data-settings-btn")
                            .with_variant(ButtonVariant::Link)
                            .xsmall()
                            .max_w_full()
                            .min_h(MIN_POINTER_TARGET)
                            .label("Settings → Data")
                            .accessibility_label("Add a knowledge folder in Settings → Data")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.settings_tab = SettingsTab::Data;
                                this.set_mode(AppMode::Settings, window, cx);
                            })),
                    ),
            );
        } else {
            let folder_names = self.state.distinct_knowledge_folder_names();
            for (idx, (folder, name)) in self
                .state
                .knowledge_folders
                .iter()
                .zip(folder_names)
                .enumerate()
            {
                let enabled = self.state.is_knowledge_folder_active(folder);
                let folder_id_toggle = folder.id.clone();
                let folder_id_index = folder.id.clone();
                let folder_id_remove = folder.id.clone();
                // Names that were told apart wrap instead of truncating, because the part that
                // differs is at the end.
                let told_apart = name != folder.name;
                let label = if told_apart {
                    name.clone()
                } else {
                    format!("{name}/")
                };
                let folder_name = folder.name.clone();
                let remove_question = folder.remove_question();
                let progress = self.state.knowledge_index_progress.get(&folder.id).copied();
                let count_label = progress.map_or_else(
                    || format!("{} indexed", folder.indexed_files),
                    |progress| progress.label(),
                );
                knowledge_section = knowledge_section.child(
                    h_flex()
                        .min_h(px(24.))
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    Icon::new(IconName::FolderOpen)
                                        .xsmall()
                                        .text_color(if enabled { p.primary } else { p.tertiary }),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_family(mono.clone())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        .min_w_0()
                                        .when(!told_apart, |this| this.truncate())
                                        .child(label.clone())
                                        .test_text(label),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .font_family(mono.clone())
                                        .font_features(tabular_mono_features())
                                        .text_color(p.tertiary)
                                        .whitespace_nowrap()
                                        .child(count_label),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap(px(4.))
                                .items_center()
                                .flex_shrink_0()
                                .child(if progress.is_some() {
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "inspector-knowledge-cancel-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .min_w(MIN_POINTER_TARGET)
                                    .min_h(MIN_POINTER_TARGET)
                                    .accessibility_label(format!("Cancel indexing {name}"))
                                    .tooltip(format!("Cancel indexing {name}"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::CancelKnowledgeIndex {
                                            folder_id: folder_id_index.clone(),
                                        });
                                        cx.notify();
                                    }))
                                } else {
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "inspector-knowledge-reindex-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .min_w(MIN_POINTER_TARGET)
                                    .min_h(MIN_POINTER_TARGET)
                                    .icon(IconName::RefreshCw)
                                    .disabled(folder.is_being_indexed())
                                    .accessibility_label(format!(
                                        "{} {name}",
                                        folder.index_action()
                                    ))
                                    .tooltip(format!("{} {name}", folder.index_action()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::ReindexKnowledgeFolder {
                                            folder_id: folder_id_index.clone(),
                                        });
                                        cx.notify();
                                    }))
                                })
                                .child(
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "inspector-knowledge-remove-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .min_w(MIN_POINTER_TARGET)
                                    .min_h(MIN_POINTER_TARGET)
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Stop indexing {name}"))
                                    .tooltip(format!(
                                        "Stop indexing {name} (files on disk are kept)"
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::KnowledgeFolder {
                                                folder_id: folder_id_remove.clone(),
                                                question: remove_question.clone(),
                                            },
                                            folder_name.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Switch::new(("inspector-knowledge-switch", idx))
                                        .small()
                                        .checked(enabled)
                                        .accessibility_label(format!(
                                            "Enable knowledge folder {name}"
                                        ))
                                        .on_change(cx.listener(move |this, checked, _, cx| {
                                            this.set_knowledge_folder_active(
                                                &folder_id_toggle,
                                                *checked,
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                );
                knowledge_section = knowledge_section.children(self.render_knowledge_index_status(
                    "inspector-knowledge",
                    idx,
                    folder,
                    &p,
                    cx,
                ));
            }
        }

        // 4. MCP Servers
        let mut mcp_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(px(3.))
            .border_b_1()
            .border_color(p.border_subtle)
            .child(section_header(
                "MCP SERVERS",
                (!self.state.mcp_servers.is_empty()).then(|| {
                    count_label(
                        self.state.connected_mcp_tool_count() as u64,
                        "tool",
                        "tools",
                    )
                }),
            ));

        if self.state.mcp_servers.is_empty() {
            mcp_section = mcp_section.child(
                v_flex()
                    .id("inspector-mcp-empty-state")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("No tool servers connected. Add one in Settings → MCP servers")
                    .w_full()
                    .min_w_0()
                    .gap(px(2.))
                    .items_start()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(12.))
                            .text_color(p.tertiary)
                            .child("No tool servers connected."),
                    )
                    .child(
                        Button::new("inspector-open-mcp-settings-btn")
                            .with_variant(ButtonVariant::Link)
                            .xsmall()
                            .max_w_full()
                            .min_h(MIN_POINTER_TARGET)
                            .label("Settings → MCP servers")
                            .accessibility_label("Add an MCP server in Settings → MCP servers")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.settings_tab = SettingsTab::Mcp;
                                this.set_mode(AppMode::Settings, window, cx);
                            })),
                    ),
            );
        } else {
            mcp_section = mcp_section.child(
                h_flex()
                    .h(if compact { px(22.) } else { px(25.) })
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .truncate()
                            .child("Send tools to the model"),
                    )
                    .child(
                        Switch::new("inspector-send-tools-switch")
                            .small()
                            .accessibility_label("Send tools to the model")
                            .checked(self.state.model_params.tools_enabled)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.model_params.tools_enabled = *checked;
                                this.commit_sampling_choice();
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            );
            // The switch is on, but the selected model gets no tools anyway.
            if self.state.model_params.tools_enabled
                && let Some(notice) = self.state.unsent_mcp_tools_notice()
            {
                mcp_section = mcp_section.child(
                    div()
                        .id("inspector-tools-not-sent")
                        .test_support()
                        .text_size(px(11.))
                        .text_color(p.warning)
                        .child(notice),
                );
            }
        }

        let server_names = self.state.distinct_mcp_server_names();
        for (idx, ((cfg, status), name)) in
            self.state.mcp_servers.iter().zip(server_names).enumerate()
        {
            let list_failure = self.state.mcp_list_failure(&cfg.id);
            let dot_color = match status {
                McpServerStatus::Connected { .. } if list_failure.is_some() => p.warning,
                McpServerStatus::Connected { .. } => p.success,
                McpServerStatus::Connecting => p.warning,
                McpServerStatus::Error(_) => p.danger,
                McpServerStatus::Disconnected => p.tertiary,
            };
            let tool_text = match status {
                McpServerStatus::Connected { tool_count } if list_failure.is_some() => {
                    format!(
                        "{} · list error",
                        count_label(*tool_count as u64, "tool", "tools")
                    )
                }
                McpServerStatus::Connected { tool_count } => {
                    count_label(*tool_count as u64, "tool", "tools")
                }
                McpServerStatus::Connecting => "connecting".into(),
                McpServerStatus::Error(_) => "error".into(),
                McpServerStatus::Disconnected => "off".into(),
            };
            let server_id = cfg.id.clone();
            let enabled = cfg.enabled;
            let told_apart = name != cfg.name;
            let switch_label = format!("Enable MCP server {name}");
            mcp_section = mcp_section.child(
                h_flex()
                    .min_h(if compact { px(22.) } else { px(25.) })
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(7.))
                            .items_center()
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.foreground)
                                    .min_w_0()
                                    .when(!told_apart, |this| this.truncate())
                                    .child(name.clone())
                                    .test_text(name),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child(tool_text),
                            ),
                    )
                    .child(
                        Switch::new(("inspector-mcp-switch", idx))
                            .small()
                            .checked(enabled)
                            .accessibility_label(switch_label)
                            .on_change(cx.listener(move |this, checked, _, cx| {
                                if let Some((srv, _)) = this
                                    .state
                                    .mcp_servers
                                    .iter_mut()
                                    .find(|(c, _)| c.id == server_id)
                                {
                                    srv.enabled = *checked;
                                }
                                this.emit_command(AppCommand::SetMcpServerEnabled {
                                    server_id: server_id.clone(),
                                    enabled: *checked,
                                });
                                cx.notify();
                            })),
                    ),
            );
        }

        // 5. Branch Tree Map
        let (branch_rows, fork_count) = self.state.cached_branch_map();

        let mut branch_section = v_flex()
            .id("inspector-branch-map")
            .role(AccessRole::Tree)
            .aria_label("Branch map")
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .pb(px(22.))
            .gap(px(2.))
            .child(section_header(
                "BRANCH MAP",
                Some(count_label(fork_count as u64, "branch", "branches")),
            ));

        if branch_rows.is_empty() {
            branch_section = branch_section.child(
                div()
                    .text_size(px(12.))
                    .text_color(p.tertiary)
                    .child("No messages yet."),
            );
        } else {
            branch_section = branch_section.child(self.render_branch_map_list(
                branch_rows.len(),
                p,
                mono.clone(),
                cx,
            ));
        }

        let panel = v_flex()
            .id("shale-inspector")
            .role(AccessRole::Region)
            .test_support()
            .aria_label("Inspector panel")
            .track_focus(&self.inspector_focus)
            .shale_focus_ring_shadow_only(p)
            .w(px(INSPECTOR_EXPANDED_WIDTH))
            .h_full()
            .flex_shrink_0()
            .bg(p.surface)
            .border_l_1()
            .border_color(p.border)
            .child(
                // Locked to px(14.) matching every section inside Inspector
                h_flex()
                    .h(px(40.))
                    .px(px(14.))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child("Inspector"),
                    )
                    .child(
                        Button::new("inspector-close-btn")
                            .ghost()
                            .xsmall()
                            .icon(IconName::PanelRightClose)
                            .accessibility_label("Close inspector")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.inspector_collapsed = true;
                                this.state.artifact_pane.restore_inspector_on_close = false;
                                this.state.inspector_user_pinned_open = false;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .child(self.render_inspector_tabs(p, window, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(match self.state.inspector_tab {
                        crate::state::InspectorTab::Request => v_flex()
                            .id("inspector-scroll-request")
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(self.render_inspector_request_tab(
                                p,
                                mono.clone(),
                                sec_py,
                                sec_gap,
                                cx,
                            ))
                            .into_any_element(),
                        crate::state::InspectorTab::Message => v_flex()
                            .id("inspector-scroll-message")
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(self.render_selected_message_section(
                                p,
                                mono.clone(),
                                sec_py,
                                sec_gap,
                                cx,
                            ))
                            .into_any_element(),
                        crate::state::InspectorTab::Overview => v_flex()
                            .id("inspector-scroll")
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(params_section)
                            .child(usage_section)
                            .child(knowledge_section)
                            .child(mcp_section)
                            .child(branch_section)
                            .into_any_element(),
                    })
                    .child(
                        // Subtle bottom scroll edge fade
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(18.))
                            .bg(p.surface.opacity(0.72)),
                    ),
            );

        div()
            .w(px(inspector_width))
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .child(panel)
            .into_any_element()
    }
}

/// Rows shown at once in the branch map. Longer maps scroll inside this viewport, so the
/// number of laid-out rows is bounded no matter how many messages the tree holds.
const BRANCH_MAP_VISIBLE_ROWS: usize = 14;

/// Vertical space between two branch map rows.
const BRANCH_MAP_ROW_GAP: f32 = 2.0;

/// Space between a branch map row's content and its right edge.
const BRANCH_MAP_ROW_PADDING: Pixels = px(4.);

impl ShaleRootView {
    /// Centers the branch map on the active leaf when the leaf changed since the last frame.
    ///
    /// Runs only on a change, so it never fights a user who scrolled away to look at an
    /// older fork. A leaf that is already visible does not move the list.
    ///
    /// A new leaf can arrive before the tree that contains it: the engine sends
    /// `ConversationUpdated` and then `ConversationLoaded`. Such a leaf has no row yet, so it is
    /// not recorded as handled, and the frame that has its row scrolls to it.
    fn sync_branch_map_scroll(&self) {
        let leaf = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.conversation().active_leaf);
        // Row height follows density, so a density change also invalidates the old offset.
        let anchor = leaf.map(|leaf| (leaf, self.state.compact_density));
        if self.branch_map_scroll_anchor.get() == anchor {
            return;
        }
        let leaf_row = self.state.branch_map_active_leaf_row();
        if let Some(row_ix) = leaf_row {
            self.branch_map_scroll
                .scroll_to_item(row_ix, ScrollStrategy::Center);
        }
        if leaf_row.is_some() || anchor.is_none() {
            self.branch_map_scroll_anchor.set(anchor);
        }
    }

    /// Virtualized branch map covering every message of the active tree.
    fn render_branch_map_list(
        &self,
        row_count: usize,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.sync_branch_map_scroll();

        let row_h = if self.state.compact_density {
            px(19.)
        } else {
            px(22.)
        };
        let row_pitch = row_h + px(BRANCH_MAP_ROW_GAP);
        let overflows = row_count > BRANCH_MAP_VISIBLE_ROWS;
        // The scrollbar lies over the right edge of the rows and takes every press on its track,
        // so the clickable branch tags must end before it.
        let row_pr = if overflows {
            Scrollbar::width() + BRANCH_MAP_ROW_PADDING
        } else {
            BRANCH_MAP_ROW_PADDING
        };
        let list = uniform_list(
            "branch-map-rows",
            row_count,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                let (rows, _) = this.state.cached_branch_map();
                range
                    .filter_map(|row_ix| {
                        let row = rows.get(row_ix)?;
                        this.render_branch_map_row(
                            row_ix,
                            row,
                            (row_h, row_pr),
                            p,
                            mono.clone(),
                            cx,
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.branch_map_scroll)
        .size_full();

        div()
            .id("branch-map")
            .role(AccessRole::Tree)
            .aria_label("Branch map")
            .test_support()
            .relative()
            .w_full()
            .h(row_pitch * row_count.min(BRANCH_MAP_VISIBLE_ROWS))
            .flex_shrink_0()
            // Plain GPUI scrolls every hovered scroll container at once. `ScrollBounce` gives a
            // wheel gesture to the map while it can move and to the Inspector at either end.
            .child(ScrollBounce::new(
                "branch-map-bounce",
                &self.branch_map_scroll,
                list,
            ))
            .when(overflows, |this| {
                this.child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.branch_map_scroll).id("branch-map-scrollbar"),
                    ),
                )
            })
    }

    fn render_branch_map_row(
        &self,
        row_ix: usize,
        row: &BranchMapRow,
        (row_h, row_pr): (Pixels, Pixels),
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tree = self.state.active_tree.as_ref()?;
        let message = tree.get(row.message_id)?;
        let conversation_id = tree.conversation().id;
        let node_id = row.message_id;
        let indent = (row.depth.min(6) as f32) * 14.0;
        let is_active = row.is_on_active_path;
        let is_leaf = row.is_active_leaf;
        let is_user = message.role == Role::User;
        let preview = format_branch_preview(&message.preview_line(64), 64);
        let branch_tag = (row.sibling_count > 1)
            .then(|| format!("{}/{}", row.sibling_index + 1, row.sibling_count));
        let aria_label = match &branch_tag {
            Some(tag) => format!("{}: {preview} (branch {tag})", message.role),
            None => format!("{}: {preview}", message.role),
        };

        let node = div()
            .id(("branch-map-node", row_ix))
            .test_support()
            .role(AccessRole::TreeItem)
            .aria_level(row.depth + 1)
            .aria_selected(is_leaf)
            .aria_label(aria_label)
            .relative()
            .cursor_pointer()
            .tab_index(0)
            .shale_focus_ring(p)
            .h(row_h)
            .pl(px(indent))
            .pr(row_pr)
            .rounded(px(5.))
            .hover(|s| s.bg(p.sidebar_hover))
            .flex()
            .items_center()
            .gap(px(6.))
            .when(row.depth > 0, |this| {
                this.child(
                    div()
                        .absolute()
                        .left(px((indent - 9.0).max(2.0)))
                        .top(px(0.))
                        .bottom(px(0.))
                        .w(px(1.))
                        .bg(if is_active {
                            p.primary.opacity(0.55)
                        } else {
                            p.border
                        }),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_branch_node(conversation_id, node_id, window, cx);
            }))
            .child(
                div()
                    .w(px(12.))
                    .h(px(12.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .flex_shrink_0()
                    .when(is_leaf, |this| this.bg(p.primary.opacity(0.25)))
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .rounded_full()
                            .when(is_user, |this| {
                                this.border_1().border_color(if is_active {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                })
                            })
                            .when(!is_user, |this| {
                                this.bg(if is_active {
                                    p.primary
                                } else {
                                    p.muted_foreground
                                })
                            }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(if is_active {
                        p.foreground
                    } else {
                        p.muted_foreground
                    })
                    .when(is_leaf, |this| this.font_weight(FontWeight::MEDIUM))
                    .child(preview),
            )
            .when_some(branch_tag, |this, tag| {
                this.child(
                    div()
                        .id(("branch-map-tag", row_ix))
                        .test_support()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono)
                        .font_features(tabular_mono_features())
                        .text_color(if is_active { p.primary } else { p.tertiary })
                        .whitespace_nowrap()
                        .flex_shrink_0()
                        .child(tag),
                )
            });

        // The list positions rows by the measured height of row 0, so the gap is part of the row.
        Some(
            div()
                .w_full()
                .h(row_h + px(BRANCH_MAP_ROW_GAP))
                .child(node)
                .into_any_element(),
        )
    }
}

fn usage_legend_row(
    label: &'static str,
    value: String,
    dot_color: gpui_kit::Hsla,
    p: ShalePalette,
    mono: gpui_kit::SharedString,
) -> impl IntoElement {
    h_flex()
        .items_center()
        .justify_between()
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(dot_color))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .whitespace_nowrap()
                        .child(label),
                ),
        )
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .font_features(tabular_mono_features())
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(value),
        )
}
