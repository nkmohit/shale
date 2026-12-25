//! Settings tab for presets.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{
    EndpointClass, MAX_FALLBACK_ATTEMPTS, PresetInstance, ProviderConfig, ProviderKind,
    ReasoningEffort, builtin_presets,
};

use crate::state::DeleteTarget;
use crate::theme::{ShalePalette, kbd_chip};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::lazy_inputs::PresetEditorInputs;
use crate::views::{MIN_POINTER_TARGET, REASONING_LEVEL_HINT, ShaleRootView};

use super::{
    settings_empty_state, settings_field_hint, settings_labeled_field, settings_page_heading,
};

impl ShaleRootView {
    /// The button that makes the edited preset use exactly this provider card.
    fn preset_instance_pill(
        &self,
        config: &ProviderConfig,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let kind = config.kind;
        let instance = PresetInstance::of(config);
        let is_selected = self.preset_editor_provider == Some(kind)
            && self
                .preset_editor_instance
                .as_ref()
                .is_some_and(|chosen| chosen.matches(config));
        Button::new(SharedString::from(format!(
            "settings-preset-instance-{}",
            config.id
        )))
        .outline()
        .xsmall()
        .selected(is_selected)
        .label(config.display_name.clone())
        .tooltip(config.effective_base_url().to_owned())
        .on_click(cx.listener(move |this, _, _, cx| {
            this.preset_editor_provider = Some(kind);
            this.preset_editor_instance = Some(instance.clone());
            cx.notify();
        }))
    }

    pub(super) fn render_settings_presets(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let builtin_ids: std::collections::HashSet<_> =
            builtin_presets().into_iter().map(|b| b.id).collect();
        let content_w = self.settings_content_width(window);
        let effective_w = content_w / self.state.ui_font_scale.max(1.0);
        let compact_fields = effective_w < 620.0;
        let stacked_fields = effective_w < 380.0;

        let mut list = v_flex().w_full().min_w_0().gap(px(10.));
        if self.state.presets.is_empty() {
            list = list.child(
                settings_empty_state(
                    "settings-presets-empty-state",
                    IconName::Bot,
                    "No presets",
                    "Create one, or restore the built-in presets.",
                    false,
                    p,
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .flex_wrap()
                        .child(
                            Button::new("settings-presets-empty-new-btn")
                                .outline()
                                .small()
                                .icon(IconName::Plus)
                                .label("New preset")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_preset_editor(window, cx);
                                    let name_in =
                                        this.ensure_preset_editor_inputs(window, cx).name.clone();
                                    name_in.update(cx, |s, cx| s.focus(window, cx));
                                    this.settings_scroll_handle.set_offset(Default::default());
                                })),
                        )
                        .child(
                            Button::new("settings-presets-empty-restore-btn")
                                .outline()
                                .small()
                                .icon(IconName::RefreshCw)
                                .label("Restore built-ins")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_builtin_presets(window, cx);
                                })),
                        ),
                ),
            );
        }
        for (idx, preset) in self.state.presets.iter().enumerate() {
            let pid = preset.id;
            let preset_name_for_delete = preset.name.clone();
            let selected = self.state.is_preset_active(pid);
            let is_builtin = builtin_ids.contains(&pid);
            let preset_for_activate = preset.clone();
            let preset_for_edit = preset.clone();
            let preset_for_dup = preset.clone();
            let scope_badge = if preset.system_prompt.trim().is_empty() {
                "Global prompt"
            } else {
                "Preset prompt"
            };
            let meta_line = {
                let mut parts = Vec::new();
                if let Some(prov) = preset.default_provider {
                    parts.push(prov.display_name().to_owned());
                }
                if let Some(ref model) = preset.default_model {
                    parts.push(model.clone());
                }
                if let Some(temp) = preset.default_params.temperature {
                    parts.push(format!("T={temp:.2}"));
                }
                if !preset.default_params.tools_enabled {
                    parts.push("Tools off".to_owned());
                }
                if !preset.enabled_mcp_servers.is_empty() {
                    parts.push(format!("{} MCP", preset.enabled_mcp_servers.len()));
                }
                if !preset.fallback.is_empty() {
                    parts.push(crate::theme::count_label(
                        preset.fallback.len() as u64,
                        "fallback",
                        "fallbacks",
                    ));
                }
                parts.join(" · ")
            };

            list = list.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .p(px(14.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(220.))
                            .max_w_full()
                            .gap(px(4.))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap(px(6.))
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child(preset.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(p.muted)
                                            .border_1()
                                            .border_color(p.border_subtle)
                                            .text_size(px(10.5))
                                            .text_color(p.tertiary)
                                            .child(if is_builtin { "Built-in" } else { "Custom" }),
                                    )
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(px(4.))
                                            .bg(if preset.system_prompt.trim().is_empty() {
                                                p.muted
                                            } else {
                                                p.primary.opacity(0.12)
                                            })
                                            .text_size(px(10.5))
                                            .text_color(if preset.system_prompt.trim().is_empty() {
                                                p.muted_foreground
                                            } else {
                                                p.primary_on_tint
                                            })
                                            .child(scope_badge),
                                    )
                                    .when_some(preset.hotkey_slot, |this, s| {
                                        this.child(kbd_chip(
                                            if cfg!(target_os = "macos") {
                                                format!("⌘{s}")
                                            } else {
                                                format!("Ctrl+{s}")
                                            },
                                            cx,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(preset.description.clone()),
                            )
                            .when(!meta_line.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w_0()
                                        .text_size(px(11.))
                                        .font_family(mono.clone())
                                        .text_color(p.tertiary)
                                        .truncate()
                                        .child(meta_line),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .gap(px(4.))
                            .items_center()
                            .flex_wrap()
                            .child(
                                Button::new((
                                    "settings-select-preset",
                                    pid.as_uuid().as_u128() as usize,
                                ))
                                .outline()
                                .xsmall()
                                .selected(selected)
                                .label(if selected { "Active" } else { "Activate" })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.apply_preset_and_sync(
                                            &preset_for_activate,
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-edit-preset-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Edit")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.start_edit_preset(&preset_for_edit, window, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-duplicate-preset-{idx}"
                                )))
                                .ghost()
                                .xsmall()
                                .label("Duplicate")
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.duplicate_preset(&preset_for_dup, window, cx);
                                    },
                                )),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "settings-delete-preset-{idx}"
                                )))
                                .ghost()
                                .danger()
                                .xsmall()
                                .icon(IconName::Delete)
                                .accessibility_label(format!("Delete preset {}", preset.name))
                                .tooltip(format!("Delete preset {}", preset.name))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.request_delete(
                                            DeleteTarget::Preset { preset_id: pid },
                                            preset_name_for_delete.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    ),
            );
        }

        // Hotkey slot selector (`None` or `1..=9`) with collision detection
        let slot_collision = self.preset_editor_hotkey_slot.and_then(|slot| {
            self.state
                .presets
                .iter()
                .find(|pr| pr.hotkey_slot == Some(slot) && Some(pr.id) != self.editing_preset_id)
                .map(|pr| (slot, pr.name.clone()))
        });
        let mut hotkey_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Hotkey slot:"),
            )
            .child(
                Button::new("settings-preset-slot-none")
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_hotkey_slot.is_none())
                    .label("None")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preset_editor_hotkey_slot = None;
                        cx.notify();
                    })),
            );
        for slot in 1u8..=9 {
            let is_sel = self.preset_editor_hotkey_slot == Some(slot);
            hotkey_row = hotkey_row.child(
                Button::new(SharedString::from(format!("settings-preset-slot-{slot}")))
                    .outline()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .selected(is_sel)
                    .label(format!("{slot}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preset_editor_hotkey_slot = Some(slot);
                        cx.notify();
                    })),
            );
        }

        // Provider selector pills
        let mut provider_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Provider:"),
            )
            .child(
                Button::new("settings-preset-provider-auto")
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_provider.is_none())
                    .label("Auto")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.preset_editor_provider = None;
                        this.preset_editor_instance = None;
                        cx.notify();
                    })),
            );
        for &kind in ProviderKind::ALL {
            let cards: Vec<&ProviderConfig> = self
                .state
                .providers
                .iter()
                .filter(|c| c.kind == kind && c.has_endpoint())
                .collect();
            // Custom endpoints share nothing but the protocol, and cards of one kind can reach
            // different services, so the preset has to say which one it means.
            if cards.len() > 1 || (kind == ProviderKind::OpenAiCompatible && !cards.is_empty()) {
                for config in cards {
                    provider_row = provider_row.child(self.preset_instance_pill(config, cx));
                }
                continue;
            }
            // A recorded provider that was removed or moved is not selected, which shows that
            // it has to be chosen again.
            let is_selected = self.preset_editor_provider == Some(kind)
                && self
                    .preset_editor_instance
                    .as_ref()
                    .is_none_or(|recorded| cards.iter().any(|c| recorded.matches(c)));
            let instance = cards.first().map(|c| PresetInstance::of(c));
            provider_row = provider_row.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-provider-{}",
                    kind.display_name()
                )))
                .outline()
                .xsmall()
                .selected(is_selected)
                .label(kind.display_name())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_provider = Some(kind);
                    this.preset_editor_instance = instance.clone();
                    cx.notify();
                })),
            );
        }

        // Reasoning effort selector pills
        let effort_options: &[(&str, Option<ReasoningEffort>)] = &[
            ("Off", None),
            ("Low", Some(ReasoningEffort::Low)),
            ("Med", Some(ReasoningEffort::Medium)),
            ("High", Some(ReasoningEffort::High)),
        ];
        let mut effort_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Reasoning:"),
            );
        for &(label, eff) in effort_options {
            let is_sel = self.preset_editor_reasoning_effort == eff;
            effort_row = effort_row.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-effort-{label}"
                )))
                .outline()
                .xsmall()
                .selected(is_sel)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_reasoning_effort = eff;
                    cx.notify();
                })),
            );
        }

        // Whether the preset offers MCP tools to the model
        let mut tools_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Tools:"),
            );
        for (label, enabled) in [("On", true), ("Off", false)] {
            tools_row = tools_row.child(
                Button::new(SharedString::from(format!("settings-preset-tools-{label}")))
                    .outline()
                    .xsmall()
                    .selected(self.preset_editor_tools_enabled == enabled)
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preset_editor_tools_enabled = enabled;
                        cx.notify();
                    })),
            );
        }

        // Bound MCP servers toggle pills. A bound server that was removed keeps its pill, because
        // it still restricts the preset until the user unbinds it.
        let mut bindable_servers: Vec<(String, String)> = self
            .state
            .mcp_servers
            .iter()
            .map(|(cfg, _)| (cfg.id.clone(), cfg.name.clone()))
            .collect();
        for id in &self.preset_editor_mcp_servers {
            if !bindable_servers.iter().any(|(known, _)| known == id) {
                bindable_servers.push((id.clone(), format!("{id} (removed)")));
            }
        }
        let mcp_binding_row = (!bindable_servers.is_empty()).then(|| {
            let mut row = h_flex()
                .w_full()
                .min_w_0()
                .gap(px(6.))
                .items_center()
                .flex_wrap()
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child("Bound MCP servers:"),
                );
            for (idx, (server_id, name)) in bindable_servers.into_iter().enumerate() {
                let is_bound = self.preset_editor_mcp_servers.contains(&server_id);
                row = row.child(
                    Button::new(SharedString::from(format!("settings-preset-mcp-{idx}")))
                        .outline()
                        .xsmall()
                        .selected(is_bound)
                        .label(name)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(pos) = this
                                .preset_editor_mcp_servers
                                .iter()
                                .position(|id| id == &server_id)
                            {
                                this.preset_editor_mcp_servers.remove(pos);
                            } else {
                                this.preset_editor_mcp_servers.push(server_id.clone());
                            }
                            cx.notify();
                        })),
                );
            }
            v_flex().w_full().min_w_0().gap(px(4.)).child(row).child(
                div()
                    .id("settings-preset-mcp-hint")
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.))
                    .text_color(p.tertiary)
                    .child(if self.preset_editor_mcp_servers.is_empty() {
                        "None selected: chats with this preset can use the tools of every enabled MCP server. Built-in web tools follow the web search switch."
                    } else {
                        "Chats with this preset can use only the MCP tools of the selected servers. Built-in web tools follow the web search switch."
                    }),
            )
        });

        let editing_title = if self.editing_preset_id.is_some() {
            "Edit preset"
        } else {
            "New preset"
        };

        #[expect(clippy::expect_used, reason = "the message says what creates it")]
        let preset_inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset_editor_inputs initialized when Presets tab is active");

        let fallback_section = self.render_preset_fallback_section(preset_inputs, p, &mono, cx);
        let name_field = settings_labeled_field(
            "settings-preset-name-label",
            "Name",
            p,
            Input::new(&preset_inputs.name)
                .id("settings-preset-name-input")
                .small()
                .aria_label("Preset name"),
        );
        let desc_field = settings_labeled_field(
            "settings-preset-desc-label",
            "Description",
            p,
            Input::new(&preset_inputs.desc)
                .id("settings-preset-desc-input")
                .small()
                .aria_label("Preset description"),
        );
        let icon_field = settings_labeled_field(
            "settings-preset-icon-label",
            "Icon",
            p,
            Input::new(&preset_inputs.icon)
                .id("settings-preset-icon-input")
                .small()
                .aria_label("Preset icon"),
        );
        let identity_fields = if stacked_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(name_field.w_full())
                .child(desc_field.w_full())
                .child(icon_field.w_full())
                .into_any_element()
        } else if compact_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap(px(8.))
                        .child(name_field.flex_1())
                        .child(icon_field.w(px(140.))),
                )
                .child(desc_field.w_full())
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .gap(px(8.))
                .child(name_field.w(px(200.)))
                .child(desc_field.flex_1())
                .child(icon_field.w(px(140.)))
                .into_any_element()
        };

        let model_field = settings_labeled_field(
            "settings-preset-model-label",
            "Model",
            p,
            Input::new(&preset_inputs.model)
                .id("settings-preset-model-input")
                .small()
                .aria_label("Preset model"),
        );
        let temp_field = settings_labeled_field(
            "settings-preset-temp-label",
            "Temperature",
            p,
            Input::new(&preset_inputs.temp)
                .id("settings-preset-temp-input")
                .small()
                .aria_label("Preset temperature"),
        )
        .child(settings_field_hint(
            "settings-preset-temp-hint",
            "0–2. Higher is more varied.",
            p,
        ));
        let top_p_field = settings_labeled_field(
            "settings-preset-top-p-label",
            "Top-p",
            p,
            Input::new(&preset_inputs.top_p)
                .id("settings-preset-top-p-input")
                .small()
                .aria_label("Preset top-p"),
        )
        .child(settings_field_hint("settings-preset-top-p-hint", "0–1", p));
        let max_tokens_field = settings_labeled_field(
            "settings-preset-max-tokens-label",
            "Max response length (tokens)",
            p,
            Input::new(&preset_inputs.max_tokens)
                .id("settings-preset-max-tokens-input")
                .small()
                .aria_label("Preset max response length (tokens)"),
        );
        let narrow_params = effective_w < 520.0;
        let param_fields = if stacked_fields || narrow_params {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(model_field.w_full())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap(px(8.))
                        .child(temp_field.flex_1())
                        .child(top_p_field.flex_1()),
                )
                .child(max_tokens_field.w_full())
                .into_any_element()
        } else if compact_fields {
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(8.))
                .child(model_field.w_full())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap(px(8.))
                        .child(temp_field.flex_1())
                        .child(top_p_field.flex_1())
                        .child(max_tokens_field.flex_1()),
                )
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .gap(px(8.))
                .child(model_field.flex_1())
                .child(temp_field.w(px(140.)))
                .child(top_p_field.w(px(100.)))
                .child(max_tokens_field.w(px(180.)))
                .into_any_element()
        };

        let create_card = v_flex()
            .id("settings-preset-editor-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label("Preset editor")
            .w_full()
            .min_w_0()
            .p(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(if self.editing_preset_id.is_some() {
                p.primary
            } else {
                p.border
            })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(editing_title),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .items_center()
                            .gap(px(6.))
                            .flex_wrap()
                            .when(self.editing_preset_id.is_some(), |this| {
                                this.child(
                                    Button::new("settings-preset-cancel-edit-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel edit")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.reset_preset_editor(window, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new("settings-save-preset-btn")
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label(if self.editing_preset_id.is_some() {
                                        "Update preset"
                                    } else {
                                        "Save preset"
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_save_custom_preset(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(identity_fields)
            .child(hotkey_row)
            .when_some(slot_collision, |this, (slot, other_name)| {
                let collision =
                    format!("Hotkey slot {slot} is already assigned to \"{other_name}\". Saving moves it to this preset.");
                this.child(
                    div()
                        .id("settings-preset-slot-collision")
                        .a11y_static_text(collision.clone())
                        .test_support()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.warning_tint(0.12))
                        .border_1()
                        .border_color(p.warning.opacity(0.4))
                        .text_size(px(11.5))
                        .text_color(p.warning_on_tint)
                        .child(collision),
                )
            })
            .child(provider_row)
            .child(param_fields)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.))
                    .child(effort_row)
                    .child(
                        div()
                            .id("settings-preset-reasoning-hint")
                            .test_support()
                            .a11y_static_text(REASONING_LEVEL_HINT)
                            .w_full()
                            .min_w_0()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child(REASONING_LEVEL_HINT),
                    ),
            )
            .child(tools_row)
            .when_some(mcp_binding_row, |this, row| this.child(row))
            .child(fallback_section)
            .child(
                settings_labeled_field(
                    "settings-preset-prompt-label",
                    "System prompt",
                    p,
                    Textarea::new(&preset_inputs.prompt).aria_label("Preset system prompt"),
                )
                .w_full(),
            );

        v_flex()
            .w_full()
            .min_w_0()
            .gap(px(12.))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .flex_wrap()
                    .child(settings_page_heading(
                        "Presets",
                        format!(
                            "Saved system prompts and model settings. Switch with {}.",
                            crate::theme::platform_shortcut("⌘1–9", "Ctrl+1–9")
                        ),
                        p,
                    ))
                    .child(
                        h_flex()
                            .min_w_0()
                            .max_w_full()
                            .gap(px(6.))
                            .items_center()
                            .flex_wrap()
                            .child(
                                Button::new("settings-new-preset-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label("New preset")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_preset_editor(window, cx);
                                        let name_in = this
                                            .ensure_preset_editor_inputs(window, cx)
                                            .name
                                            .clone();
                                        name_in.update(cx, |s, cx| s.focus(window, cx));
                                    })),
                            )
                            .child(
                                Button::new("settings-reset-builtin-presets-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Restore built-ins")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_builtin_presets(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(create_card)
            .child(list)
    }

    #[inline(never)]
    fn render_preset_fallback_section(
        &self,
        preset_inputs: &PresetEditorInputs,
        p: ShalePalette,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let edited_stays_local = self
            .editing_preset_id
            .and_then(|id| self.state.presets.iter().find(|pr| pr.id == id))
            .is_some_and(|pr| pr.stays_local());
        let fallback_provider_cards: Vec<&ProviderConfig> = self
            .state
            .providers
            .iter()
            .filter(|c| c.has_endpoint())
            .collect();
        let mut fallback_provider_pills = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .items_center()
            .flex_wrap()
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .mr(px(4.))
                    .child("Fallback models:"),
            );
        for config in &fallback_provider_cards {
            let pid = config.id;
            let is_sel = self.preset_editor_fallback_provider == Some(pid);
            let hosted_blocked =
                edited_stays_local && config.endpoint_class() == EndpointClass::Hosted;
            let label = if hosted_blocked {
                SharedString::from(format!("{} (hosted)", config.display_name))
            } else {
                SharedString::from(config.display_name.clone())
            };
            fallback_provider_pills = fallback_provider_pills.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-fallback-provider-{pid}"
                )))
                .outline()
                .xsmall()
                .selected(is_sel)
                .label(label)
                .tooltip(config.effective_base_url().to_owned())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_fallback_provider = Some(pid);
                    cx.notify();
                })),
            );
        }
        let fallback_add_row = h_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.))
            .items_center()
            .flex_wrap()
            .child(
                div().flex_1().min_w(px(180.)).child(
                    Input::new(&preset_inputs.fallback_model)
                        .id("settings-preset-fallback-model-input")
                        .small()
                        .aria_label("Fallback model ID"),
                ),
            )
            .child(
                Button::new("settings-preset-add-fallback-btn")
                    .outline()
                    .xsmall()
                    .icon(IconName::Plus)
                    .label("Add fallback")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_preset_fallback(window, cx);
                    })),
            );
        let fallback_count = self.preset_editor_fallback.len();
        let mut fallback_entries = v_flex().w_full().min_w_0().gap(px(4.));
        let mut has_blocked_hosted = false;
        let has_excess_fallbacks = fallback_count > MAX_FALLBACK_ATTEMPTS;
        for (fb_idx, (fb_pid, fb_model)) in self.preset_editor_fallback.iter().enumerate() {
            let card = self.state.providers.iter().find(|c| c.id == *fb_pid);
            let provider_name = card.map_or("Removed provider", |c| c.display_name.as_str());
            let is_hosted_blocked = edited_stays_local
                && card.is_some_and(|c| c.endpoint_class() == EndpointClass::Hosted);
            let is_past_limit = fb_idx >= MAX_FALLBACK_ATTEMPTS;
            has_blocked_hosted |= is_hosted_blocked;
            let entry_label = if is_hosted_blocked {
                format!(
                    "{}. {provider_name} · {fb_model} (blocked on local-only)",
                    fb_idx + 1
                )
            } else if is_past_limit {
                format!(
                    "{}. {provider_name} · {fb_model} (not tried — max {MAX_FALLBACK_ATTEMPTS})",
                    fb_idx + 1
                )
            } else {
                format!("{}. {provider_name} · {fb_model}", fb_idx + 1)
            };
            let up_label = SharedString::from(format!("Move fallback {fb_model} up"));
            let down_label = SharedString::from(format!("Move fallback {fb_model} down"));
            let remove_label = SharedString::from(format!("Remove fallback {fb_model}"));
            let warn_row = is_hosted_blocked || is_past_limit;
            fallback_entries =
                fallback_entries.child(
                    h_flex()
                        .id(SharedString::from(format!(
                            "settings-preset-fallback-row-{fb_idx}"
                        )))
                        .test_support()
                        .w_full()
                        .min_w_0()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .bg(p.muted)
                        .border_1()
                        .border_color(if warn_row {
                            p.warning.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .text_size(px(11.5))
                                .font_family(mono.clone())
                                .text_color(if warn_row {
                                    p.warning_on_tint
                                } else {
                                    p.foreground
                                })
                                .truncate()
                                .child(entry_label),
                        )
                        .child(
                            h_flex()
                                .gap(px(2.))
                                .flex_shrink_0()
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-preset-fallback-up-{fb_idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronUp)
                                    .disabled(fb_idx == 0)
                                    .accessibility_label(up_label.clone())
                                    .tooltip(up_label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if fb_idx > 0 && fb_idx < this.preset_editor_fallback.len()
                                        {
                                            this.preset_editor_fallback.swap(fb_idx - 1, fb_idx);
                                            cx.notify();
                                        }
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-preset-fallback-down-{fb_idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::ChevronDown)
                                    .disabled(fb_idx + 1 >= fallback_count)
                                    .accessibility_label(down_label.clone())
                                    .tooltip(down_label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if fb_idx + 1 < this.preset_editor_fallback.len() {
                                            this.preset_editor_fallback.swap(fb_idx, fb_idx + 1);
                                            cx.notify();
                                        }
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "settings-preset-fallback-remove-{fb_idx}"
                                    )))
                                    .ghost()
                                    .danger()
                                    .xsmall()
                                    .icon(IconName::Delete)
                                    .accessibility_label(remove_label.clone())
                                    .tooltip(remove_label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if fb_idx < this.preset_editor_fallback.len() {
                                            this.preset_editor_fallback.remove(fb_idx);
                                            cx.notify();
                                        }
                                    })),
                                ),
                        ),
                );
        }
        let fallback_hint = if has_blocked_hosted {
            SharedString::from(
                "Hosted fallbacks are skipped while this preset stays on your device or local network.",
            )
        } else if has_excess_fallbacks {
            SharedString::from(format!(
                "Only the first {MAX_FALLBACK_ATTEMPTS} fallbacks are tried per turn."
            ))
        } else {
            SharedString::from(
                "Tried in order if the primary fails before output starts (transient, rate-limit, auth, or quota errors). Local-only presets never fall back to hosted providers.",
            )
        };
        v_flex()
            .id("settings-preset-fallback-section")
            .test_support()
            .w_full()
            .min_w_0()
            .gap(px(6.))
            .child(fallback_provider_pills)
            .when(!fallback_provider_cards.is_empty(), |this| {
                this.child(fallback_add_row)
            })
            .when(fallback_count > 0, |this| this.child(fallback_entries))
            .child(
                div()
                    .id("settings-preset-fallback-hint")
                    .test_support()
                    .w_full()
                    .min_w_0()
                    .text_size(px(11.))
                    .text_color(if has_blocked_hosted || has_excess_fallbacks {
                        p.warning_on_tint
                    } else {
                        p.tertiary
                    })
                    .child(fallback_hint),
            )
            .into_any_element()
    }
}
