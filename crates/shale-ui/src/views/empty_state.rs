//! Elevated Raycast-style empty state with Indigo-glow strata mark, 3 1-click onboarding cards, and preset chips.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, box_shadow, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};
use shale_core::AppCommand;

use crate::state::{AppMode, SettingsTab, short_preset_label};
use crate::theme::{
    ShalePalette, kbd_chip, platform_shortcut, shale_strata_mark, tabular_mono_features,
};
use crate::views::ShaleRootView;

type CardClickHandler = Box<dyn Fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>)>;

impl ShaleRootView {
    pub(crate) fn render_empty_state(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let ollama_detected = self.state.local_ollama_detected;
        let online_local_count = self
            .state
            .discovered_runtimes
            .iter()
            .filter(|r| r.online)
            .count();
        let any_local_online = ollama_detected || online_local_count > 0;
        let local_desc: String = if online_local_count > 0 {
            format!(
                "{online_local_count} local runtime{} online — ready to chat",
                if online_local_count == 1 { "" } else { "s" }
            )
        } else if ollama_detected {
            "Ollama detected on :11434 — scan for more runtimes".into()
        } else {
            "Auto-discover Ollama, LM Studio, vLLM & llama.cpp".into()
        };

        let active_preset_id = self.state.active_preset_id;
        let presets = self.state.presets.clone();
        let center_w = self.estimated_center_width(window);
        let stack_cards = center_w < 620.0;

        let quick_card = |id: &'static str,
                          icon: IconName,
                          title: &'static str,
                          desc: String,
                          shortcut: Option<&'static str>,
                          status_dot: bool,
                          on_click: CardClickHandler,
                          cx: &mut Context<Self>| {
            v_flex()
                .id(id)
                .test_support()
                .aria_label(title)
                .cursor_pointer()
                .flex_1()
                .min_w(px(196.))
                .min_h(px(104.))
                .p(px(14.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .hover(|s| s.bg(p.sidebar_hover).border_color(p.input_border))
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_click(this, window, cx);
                }))
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(30.))
                                .h(px(30.))
                                .rounded(px(7.))
                                .bg(p.primary.opacity(0.12))
                                .border_1()
                                .border_color(p.primary.opacity(0.28))
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .child(Icon::new(icon).small().text_color(p.primary)),
                        )
                        .when_some(shortcut, |this, sc| this.child(kbd_chip(sc, cx)))
                        .when(shortcut.is_none() && status_dot, |this| {
                            this.child(
                                h_flex()
                                    .gap(px(5.))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded_full()
                                    .bg(p.success.opacity(0.14))
                                    .border_1()
                                    .border_color(p.success.opacity(0.35))
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(p.success)
                                            .flex_shrink_0(),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.success)
                                            .whitespace_nowrap()
                                            .child("Online"),
                                    ),
                            )
                        }),
                )
                .child(
                    v_flex()
                        .gap(px(3.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.foreground)
                                .truncate()
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .line_height(px(17.))
                                .child(desc),
                        ),
                )
        };

        let card_import = quick_card(
            "empty-card-import",
            IconName::Inbox,
            "Import chats",
            "ChatGPT, Claude, Cherry Studio, Chatbox & Open WebUI".into(),
            None,
            false,
            Box::new(|this, window, cx| {
                this.state.settings_tab = SettingsTab::Data;
                this.set_mode(AppMode::Settings, window, cx);
            }),
            cx,
        );

        let card_local = quick_card(
            "empty-card-local",
            IconName::Cpu,
            "Connect local models",
            local_desc,
            None,
            any_local_online,
            Box::new(|this, window, cx| {
                this.trigger_local_runtime_discovery(cx);
                this.state.settings_tab = SettingsTab::Providers;
                this.set_mode(AppMode::Settings, window, cx);
            }),
            cx,
        );

        let card_arena = quick_card(
            "empty-card-arena",
            IconName::LayoutDashboard,
            "Launch 4-Model Arena",
            "Compare Claude, GPT, Gemini & local Llama side-by-side".into(),
            Some(platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
            false,
            Box::new(|this, window, cx| {
                this.set_mode(AppMode::Arena, window, cx);
            }),
            cx,
        );

        let mut preset_row = h_flex().gap(px(8.)).flex_wrap().justify_center();
        for preset in presets.into_iter().take(5) {
            let preset_id = preset.id;
            let is_active = active_preset_id == Some(preset_id);
            let slot_label = preset.hotkey_slot.map(|s| {
                if cfg!(target_os = "macos") {
                    format!("⌘{s}")
                } else {
                    format!("Ctrl+{s}")
                }
            });
            let name = short_preset_label(&preset.name);
            let preset_clone = preset;

            preset_row = preset_row.child(
                div()
                    .id(("empty-preset", preset_id.as_uuid().as_u128() as usize))
                    .cursor_pointer()
                    .h(px(28.))
                    .px(px(10.))
                    .rounded_full()
                    .border_1()
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .when(is_active, |this| {
                        this.bg(p.primary.opacity(0.14))
                            .border_color(p.primary.opacity(0.45))
                            .text_color(p.primary)
                    })
                    .when(!is_active, |this| {
                        this.bg(p.surface)
                            .border_color(p.border)
                            .text_color(p.muted_foreground)
                            .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_preset_and_sync(&preset_clone, window, cx);
                        this.emit_command(AppCommand::SelectPreset { preset_id });
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .child(name),
                    )
                    .when_some(slot_label, |this, sc| {
                        this.child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(cx.theme().mono_font_family.clone())
                                .font_features(tabular_mono_features())
                                .text_color(if is_active { p.primary } else { p.tertiary })
                                .whitespace_nowrap()
                                .child(sc),
                        )
                    }),
            );
        }

        let cards_row = if stack_cards {
            v_flex()
                .w_full()
                .pt(px(10.))
                .gap(px(10.))
                .child(card_import)
                .child(card_local)
                .child(card_arena)
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .pt(px(10.))
                .gap(px(12.))
                .items_stretch()
                .child(card_import)
                .child(card_local)
                .child(card_arena)
                .into_any_element()
        };

        let glow_badge = div()
            .w(px(68.))
            .h(px(68.))
            .rounded(px(18.))
            .bg(p.primary.opacity(if p.is_dark { 0.10 } else { 0.08 }))
            .border_1()
            .border_color(p.primary.opacity(if p.is_dark { 0.30 } else { 0.24 }))
            .shadow(vec![
                box_shadow(
                    0.,
                    0.,
                    32.,
                    2.,
                    p.primary.opacity(if p.is_dark { 0.24 } else { 0.14 }),
                ),
                box_shadow(
                    0.,
                    6.,
                    16.,
                    -4.,
                    p.primary.opacity(if p.is_dark { 0.18 } else { 0.10 }),
                ),
            ])
            .flex()
            .items_center()
            .justify_center()
            .child(shale_strata_mark(36., p.primary, p.muted_foreground));

        v_flex()
            .id("shale-empty-state")
            .test_support()
            .aria_label("New chat welcome")
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(p.background)
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_center()
                    .px(px(24.))
                    .pb(px(24.))
                    .child(
                        v_flex()
                            .max_w(px(740.))
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(px(14.))
                            .child(glow_badge)
                            .child(
                                v_flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .child(
                                        div()
                                            .text_size(px(22.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.foreground)
                                            .child("What are we building?"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .text_color(p.muted_foreground)
                                            .text_center()
                                            .child(
                                                "Local-first. Any model. Your keys stay in the OS keychain.",
                                            ),
                                    ),
                            )
                            .child(cards_row)
                            .child(div().pt(px(6.)).w_full().child(preset_row)),
                    ),
            )
            .child(self.render_composer(window, cx))
    }
}
