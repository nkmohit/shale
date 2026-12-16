//! Right 320px collapsible Inspector with Model Parameters, Session Usage, Knowledge, MCP Servers, and Branch Map.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::spring;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px, relative,
};
use shale_core::{AppCommand, McpServerStatus, ReasoningEffort, Role};

use crate::motion::{INSPECTOR_COLLAPSED_WIDTH, INSPECTOR_EXPANDED_WIDTH, panel_spring};
use crate::state::format_branch_preview;
use crate::theme::{ShalePalette, format_number, format_usd, tabular_mono_features};
use crate::views::ShaleRootView;

impl ShaleRootView {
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
                    .test_support()
                    .aria_label("Inspector collapsed")
                    .into_any_element();
            }
            let p = ShalePalette::from_app(cx);
            return div()
                .id("shale-inspector-collapsed")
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
        let branch_row_h = if compact { px(19.) } else { px(22.) };

        let temp = self.state.model_params.temperature.unwrap_or(0.7);
        let top_p = self.state.model_params.top_p.unwrap_or(0.95);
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
        let effort_btn =
            |label: &'static str, target: Option<ReasoningEffort>, cx: &mut Context<Self>| {
                let active = effort == target;
                div()
                    .id(gpui_kit::SharedString::from(format!("effort-{label}")))
                    .test_support()
                    .aria_label(format!("Reasoning effort {label}"))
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
                    .when(active, |this| {
                        this.bg(p.background)
                            .border_1()
                            .border_color(p.input_border)
                            .text_color(p.foreground)
                    })
                    .when(!active, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.text_color(p.foreground))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.model_params.reasoning_effort = target;
                        this.persist_preferences();
                        cx.notify();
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
                    .child(Slider::new(&self.temp_slider).horizontal()),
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
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .whitespace_nowrap()
                                    .child(format!("{top_p:.2}")),
                            ),
                    )
                    .child(Slider::new(&self.top_p_slider).horizontal()),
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
                        div().w(px(90.)).child(
                            Input::new(&self.max_tokens_input)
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
                            .text_size(px(11.5))
                            .text_color(p.muted_foreground)
                            .child("Reasoning"),
                    )
                    .child(
                        h_flex()
                            .w(px(184.))
                            .h(px(24.))
                            .p(px(2.))
                            .gap(px(2.))
                            .rounded(px(6.))
                            .bg(p.elevated)
                            .child(effort_btn("Off", None, cx))
                            .child(effort_btn("Low", Some(ReasoningEffort::Low), cx))
                            .child(effort_btn("Med", Some(ReasoningEffort::Medium), cx))
                            .child(effort_btn("High", Some(ReasoningEffort::High), cx)),
                    ),
            )
            .child(
                h_flex()
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(p.muted)
                    .border_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .gap(px(6.))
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
                    ),
            );

        // 2. Session Usage
        let (usage, session_cost) = self
            .state
            .active_tree
            .as_ref()
            .map(shale_core::ConversationTree::active_path_usage_and_cost)
            .unwrap_or_default();
        let cached_in = usage.cached_tokens.min(usage.input_tokens);
        let uncached_in = usage.input_tokens.saturating_sub(cached_in);
        let output_tok = usage.output_tokens;
        let total_tokens = uncached_in + cached_in + output_tok;
        let session_cost_label = format_usd(session_cost);
        let ctx_window = self
            .state
            .active_model_info()
            .map_or(200_000, |m| u64::from(m.context_window));
        let ctx_pct = ((total_tokens as f64 / ctx_window.max(1) as f64) * 100.0).min(100.0);
        let bar_denom = total_tokens.max(1) as f32;
        let in_ratio = (uncached_in as f32 / bar_denom).clamp(0.0, 1.0);
        let cache_ratio = (cached_in as f32 / bar_denom).clamp(0.0, 1.0);
        let out_ratio = (output_tok as f32 / bar_denom).clamp(0.0, 1.0);

        let usage_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .gap(if compact { px(3.) } else { px(5.) })
            .border_b_1()
            .border_color(p.border_subtle)
            .child(section_header(
                "SESSION USAGE",
                Some(format!("{ctx_pct:.1}% of {}k", ctx_window / 1000)),
            ))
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
                            .aria_label(format!("Session cost {session_cost_label}"))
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

        // 3. Local Knowledge Folders (shown when attached)
        let knowledge_section = (!self.state.knowledge_folders.is_empty()).then(|| {
            let total_files: usize = self
                .state
                .knowledge_folders
                .iter()
                .filter(|f| f.enabled)
                .map(|f| f.indexed_files)
                .sum();
            let mut sec = v_flex()
                .w_full()
                .px(px(14.))
                .py(sec_py)
                .gap(px(4.))
                .border_b_1()
                .border_color(p.border_subtle)
                .child(section_header(
                    "LOCAL KNOWLEDGE",
                    Some(format!("{total_files} files")),
                ));
            for (idx, folder) in self.state.knowledge_folders.iter().enumerate() {
                let enabled = folder.enabled;
                let folder_id_toggle = folder.id.clone();
                let folder_id_reindex = folder.id.clone();
                let folder_id_remove = folder.id.clone();
                let label = format!("{}/", folder.name);
                let count_label = format!("{} indexed", folder.indexed_files);
                sec = sec.child(
                    h_flex()
                        .h(px(24.))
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
                                        .truncate()
                                        .child(label),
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
                                .gap(px(3.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "inspector-knowledge-reindex-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .accessibility_label(format!("Reindex folder {idx}"))
                                    .tooltip("Reindex folder")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.emit_command(AppCommand::ReindexKnowledgeFolder {
                                            folder_id: folder_id_reindex.clone(),
                                        });
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(gpui_kit::SharedString::from(format!(
                                        "inspector-knowledge-remove-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(format!("Remove folder {idx}"))
                                    .tooltip("Remove folder")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state
                                            .knowledge_folders
                                            .retain(|f| f.id != folder_id_remove);
                                        this.emit_command(AppCommand::RemoveKnowledgeFolder {
                                            folder_id: folder_id_remove.clone(),
                                        });
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Switch::new(("inspector-knowledge-switch", idx))
                                        .small()
                                        .checked(enabled)
                                        .on_change(cx.listener(move |this, checked, _, cx| {
                                            if let Some(f) =
                                                this.state.knowledge_folders.get_mut(idx)
                                            {
                                                f.enabled = *checked;
                                            }
                                            this.emit_command(AppCommand::ToggleKnowledgeFolder {
                                                folder_id: folder_id_toggle.clone(),
                                                enabled: *checked,
                                            });
                                            cx.notify();
                                        })),
                                ),
                        ),
                );
            }
            sec
        });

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
                Some(format!("{} tools", self.state.connected_mcp_tool_count())),
            ));

        for (idx, (cfg, status)) in self.state.mcp_servers.iter().enumerate() {
            let dot_color = match status {
                McpServerStatus::Connected { .. } => p.success,
                McpServerStatus::Connecting => p.warning,
                McpServerStatus::Error(_) => p.danger,
                McpServerStatus::Disconnected => p.tertiary,
            };
            let tool_text = match status {
                McpServerStatus::Connected { tool_count } => format!("{tool_count} tools"),
                McpServerStatus::Connecting => "connecting".into(),
                McpServerStatus::Error(_) => "error".into(),
                McpServerStatus::Disconnected => "off".into(),
            };
            let server_id = cfg.id.clone();
            let enabled = cfg.enabled;
            let name = cfg.name.clone();
            mcp_section = mcp_section.child(
                h_flex()
                    .h(if compact { px(22.) } else { px(25.) })
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .gap(px(7.))
                            .items_center()
                            .min_w_0()
                            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(dot_color))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.foreground)
                                    .truncate()
                                    .child(name),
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
        let (subtree_nodes, fork_count) = self
            .state
            .active_tree
            .as_ref()
            .map(|tree| bounded_branch_map(&self.state, tree, 40))
            .unwrap_or_default();
        let conv_id = self.state.active_tree.as_ref().map(|t| t.conversation().id);

        let mut branch_section = v_flex()
            .w_full()
            .px(px(14.))
            .py(sec_py)
            .pb(px(22.))
            .gap(px(2.))
            .child(section_header(
                "BRANCH MAP",
                Some(if fork_count == 1 {
                    "1 fork".into()
                } else {
                    format!("{fork_count} forks")
                }),
            ));

        if subtree_nodes.is_empty() {
            branch_section = branch_section.child(
                div()
                    .text_size(px(12.))
                    .text_color(p.tertiary)
                    .child("No messages yet."),
            );
        } else {
            for (idx, node) in subtree_nodes.into_iter().take(40).enumerate() {
                let node_id = node.message_id;
                let indent = (node.depth.min(6) as f32) * 14.0;
                let is_active = node.is_on_active_path;
                let is_leaf = node.is_active_leaf;
                let is_user = node.role == Role::User;
                let preview = format_branch_preview(&node.preview, 64);
                let branch_tag = if node.sibling_count > 1 {
                    Some(format!("{}/{}", node.sibling_index + 1, node.sibling_count))
                } else {
                    None
                };

                branch_section = branch_section.child(
                    div()
                        .id(("branch-map-node", idx))
                        .relative()
                        .cursor_pointer()
                        .h(branch_row_h)
                        .pl(px(indent))
                        .pr(px(4.))
                        .rounded(px(5.))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when(node.depth > 0, |this| {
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(cid) = conv_id {
                                this.select_branch_node(cid, node_id, cx);
                            }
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
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(if is_active { p.primary } else { p.tertiary })
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(tag),
                            )
                        }),
                );
            }
        }

        let panel = v_flex()
            .id("shale-inspector")
            .test_support()
            .aria_label("Inspector panel")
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
                                this.state.inspector_user_pinned_open = false;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .id("inspector-scroll")
                            .size_full()
                            .overflow_y_scrollbar()
                            .child(params_section)
                            .child(usage_section)
                            .when_some(knowledge_section, |this, k| this.child(k))
                            .child(mcp_section)
                            .child(branch_section),
                    )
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

fn bounded_branch_map(
    state: &crate::state::ShaleUiState,
    tree: &shale_core::ConversationTree,
    limit: usize,
) -> (Vec<shale_core::SubtreeNode>, usize) {
    if tree.len() <= 200 {
        let nodes = tree.subtree_map();
        let forks = nodes
            .iter()
            .filter(|n| n.sibling_count > 1 && n.sibling_index > 0)
            .count();
        return (nodes, forks);
    }

    let active_leaf = tree.conversation().active_leaf;
    let total = state.active_message_count();
    let start = total.saturating_sub(limit);
    let mut nodes = Vec::with_capacity(limit.min(total));
    let mut forks = 0usize;
    for (offset, row_ix) in (start..total).enumerate() {
        let Some(cached) = state.active_path_node(row_ix) else {
            continue;
        };
        let Some(msg) = tree.get(cached.message_id) else {
            continue;
        };
        let sib_idx = cached.sibling_index;
        let sib_total = cached.sibling_count;
        if sib_total > 1 {
            forks += sib_total - 1;
        }
        let preview = format_branch_preview(&msg.content, 56);
        nodes.push(shale_core::SubtreeNode {
            message_id: msg.id,
            parent_id: msg.parent_id,
            role: msg.role,
            preview,
            depth: offset.min(6),
            sibling_index: sib_idx,
            sibling_count: sib_total,
            is_on_active_path: true,
            is_active_leaf: active_leaf == Some(msg.id),
            model_id: msg.model_id.clone(),
            status: msg.status.clone(),
            children: tree.children_of(Some(msg.id)).to_vec(),
        });
    }
    (nodes, forks)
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
