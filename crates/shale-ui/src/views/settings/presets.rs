//! Settings → Assistant Presets tab (preset creation, editing, hotkeys, and MCP allowlists).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::{AppCommand, ProviderKind, ReasoningEffort, builtin_presets};

use crate::theme::{ShalePalette, kbd_chip};
use crate::views::ShaleRootView;

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_presets(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let active_id = self.state.active_preset_id;
        let builtin_ids: std::collections::HashSet<_> =
            builtin_presets().into_iter().map(|b| b.id).collect();

        let mut list = v_flex().w_full().gap(px(10.));
        for (idx, preset) in self.state.presets.iter().enumerate() {
            let pid = preset.id;
            let selected = active_id == Some(pid);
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
                if !preset.enabled_mcp_servers.is_empty() {
                    parts.push(format!("{} MCP", preset.enabled_mcp_servers.len()));
                }
                parts.join(" · ")
            };

            list = list.child(
                h_flex()
                    .p(px(14.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(4.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        div()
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
                                                p.primary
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
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(preset.description.clone()),
                            )
                            .when(!meta_line.is_empty(), |this| {
                                this.child(
                                    div()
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
                            .gap(px(4.))
                            .items_center()
                            .flex_shrink_0()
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
                                        this.emit_command(AppCommand::SelectPreset {
                                            preset_id: pid,
                                        });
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
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.state.presets.retain(|pr| pr.id != pid);
                                        if this.state.active_preset_id == Some(pid) {
                                            this.state.active_preset_id =
                                                this.state.presets.first().map(|pr| pr.id);
                                        }
                                        if this.editing_preset_id == Some(pid) {
                                            this.editing_preset_id = None;
                                        }
                                        this.emit_command(AppCommand::DeletePreset {
                                            preset_id: pid,
                                        });
                                        cx.notify();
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
                        cx.notify();
                    })),
            );
        for &prov in ProviderKind::ALL {
            let is_sel = self.preset_editor_provider == Some(prov);
            provider_row = provider_row.child(
                Button::new(SharedString::from(format!(
                    "settings-preset-provider-{}",
                    prov.display_name()
                )))
                .outline()
                .xsmall()
                .selected(is_sel)
                .label(prov.display_name())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.preset_editor_provider = Some(prov);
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
        let mut effort_row = h_flex().gap(px(4.)).items_center().child(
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

        // Bound MCP servers toggle pills
        let mcp_binding_row = (!self.state.mcp_servers.is_empty()).then(|| {
            let mut row = h_flex().gap(px(6.)).items_center().flex_wrap().child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child("Bound MCP servers:"),
            );
            for (idx, (cfg, _)) in self.state.mcp_servers.iter().enumerate() {
                let server_id = cfg.id.clone();
                let is_bound = self.preset_editor_mcp_servers.contains(&server_id);
                row = row.child(
                    Button::new(SharedString::from(format!("settings-preset-mcp-{idx}")))
                        .outline()
                        .xsmall()
                        .selected(is_bound)
                        .label(cfg.name.clone())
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
            row
        });

        let editing_title = if self.editing_preset_id.is_some() {
            "Edit Preset"
        } else {
            "Create Custom Preset"
        };

        let create_card = v_flex()
            .id("settings-preset-editor-card")
            .test_support()
            .aria_label("Assistant preset editor")
            .w_full()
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
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(editing_title),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.))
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
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&self.new_preset_name_input)
                                .id("settings-preset-name-input")
                                .small()
                                .aria_label("Preset name"),
                        ),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.new_preset_desc_input)
                                .id("settings-preset-desc-input")
                                .small()
                                .aria_label("Preset description"),
                        ),
                    )
                    .child(
                        div().w(px(130.)).child(
                            Input::new(&self.new_preset_icon_input)
                                .id("settings-preset-icon-input")
                                .small()
                                .aria_label("Preset icon"),
                        ),
                    ),
            )
            .child(hotkey_row)
            .when_some(slot_collision, |this, (slot, other_name)| {
                this.child(
                    div()
                        .id("settings-preset-slot-collision")
                        .test_support()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .bg(p.warning.opacity(0.12))
                        .border_1()
                        .border_color(p.warning.opacity(0.4))
                        .text_size(px(11.5))
                        .text_color(p.warning)
                        .child(format!(
                            "Hotkey slot {slot} is already assigned to \"{other_name}\"."
                        )),
                )
            })
            .child(provider_row)
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.new_preset_model_input)
                                .id("settings-preset-model-input")
                                .small()
                                .aria_label("Default model ID"),
                        ),
                    )
                    .child(
                        div().w(px(100.)).child(
                            Input::new(&self.new_preset_temp_input)
                                .id("settings-preset-temp-input")
                                .small()
                                .aria_label("Default temperature"),
                        ),
                    )
                    .child(
                        div().w(px(100.)).child(
                            Input::new(&self.new_preset_top_p_input)
                                .id("settings-preset-top-p-input")
                                .small()
                                .aria_label("Default top-p"),
                        ),
                    )
                    .child(
                        div().w(px(100.)).child(
                            Input::new(&self.new_preset_max_tokens_input)
                                .id("settings-preset-max-tokens-input")
                                .small()
                                .aria_label("Default max tokens"),
                        ),
                    ),
            )
            .child(effort_row)
            .when_some(mcp_binding_row, |this, row| this.child(row))
            .child(Textarea::new(&self.new_preset_prompt_input).aria_label("Preset system prompt"));

        v_flex()
            .w_full()
            .gap(px(12.))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(settings_page_heading(
                        "Assistant Presets",
                        "Instant workspace personas bound to numeric hotkeys and model parameters.",
                        p,
                    ))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .flex_shrink_0()
                            .child(
                                Button::new("settings-new-preset-btn")
                                    .outline()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .label("New Preset")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_preset_editor(window, cx);
                                        this.new_preset_name_input
                                            .update(cx, |s, cx| s.focus(window, cx));
                                    })),
                            )
                            .child(
                                Button::new("settings-reset-builtin-presets-btn")
                                    .ghost()
                                    .xsmall()
                                    .label("Reset Built-ins")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset_builtin_presets(cx);
                                    })),
                            ),
                    ),
            )
            .child(create_card)
            .child(list)
    }
}
