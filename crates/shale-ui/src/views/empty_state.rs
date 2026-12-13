//! Empty-conversation welcome view with Shale strata mark, responsive 2x2 quick cards, and preset chips.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};
use shale_core::AppCommand;

use crate::state::{AppMode, SettingsTab};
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
        let active_preset_id = self.state.active_preset_id;
        let presets = self.state.presets.clone();
        let center_w = self.estimated_center_width(window);
        let stack_cards = center_w < 500.0;

        let quick_card = |id: &'static str,
                          icon: IconName,
                          title: &'static str,
                          desc: &'static str,
                          shortcut: Option<&'static str>,
                          status_dot: bool,
                          on_click: CardClickHandler,
                          cx: &mut Context<Self>| {
            div()
                .id(id)
                .cursor_pointer()
                .flex_1()
                .min_w(px(210.))
                .min_h(px(78.))
                .p(px(12.))
                .rounded(px(8.))
                .bg(p.background)
                .border_1()
                .border_color(p.border)
                .hover(|s| s.bg(p.sidebar_hover).border_color(p.input_border))
                .flex()
                .items_start()
                .gap(px(12.))
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_click(this, window, cx);
                }))
                .child(
                    div()
                        .w(px(30.))
                        .h(px(30.))
                        .rounded(px(6.))
                        .bg(p.elevated)
                        .border_1()
                        .border_color(p.border_subtle)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(Icon::new(icon).small().text_color(p.primary)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.))
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.foreground)
                                                .truncate()
                                                .child(title),
                                        )
                                        .when(status_dot, |this| {
                                            this.child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(p.success)
                                                    .flex_shrink_0(),
                                            )
                                        }),
                                )
                                .when_some(shortcut, |this, sc| this.child(kbd_chip(sc, cx))),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted_foreground)
                                .line_height(px(16.))
                                .child(desc),
                        ),
                )
        };

        let card1 = quick_card(
            "empty-card-new-chat",
            IconName::Plus,
            "New chat",
            "Start a fresh branched thread",
            Some(platform_shortcut("⌘N", "Ctrl+N")),
            false,
            Box::new(|this, window, cx| {
                this.composer_input
                    .update(cx, |state, cx| state.focus(window, cx));
            }),
            cx,
        );

        let card2 = quick_card(
            "empty-card-arena",
            IconName::LayoutDashboard,
            "4-model Arena",
            "Compare Claude, GPT, Gemini, Llama",
            Some(platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
            false,
            Box::new(|this, window, cx| {
                this.set_mode(AppMode::Arena, window, cx);
            }),
            cx,
        );

        let card3 = quick_card(
            "empty-card-local",
            IconName::Cpu,
            "Connect local model",
            if ollama_detected {
                "Ollama detected on :11434"
            } else {
                "Configure Ollama or LM Studio"
            },
            None,
            ollama_detected,
            Box::new(|this, window, cx| {
                this.state.settings_tab = SettingsTab::Providers;
                this.set_mode(AppMode::Settings, window, cx);
            }),
            cx,
        );

        let card4 = quick_card(
            "empty-card-import",
            IconName::Inbox,
            "Import ChatGPT export",
            "Bring conversations.json, keep branches",
            None,
            false,
            Box::new(|this, window, cx| {
                this.state.settings_tab = SettingsTab::Data;
                this.set_mode(AppMode::Settings, window, cx);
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
            let name = preset.name.clone();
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

        let cards_grid = if stack_cards {
            v_flex()
                .w_full()
                .pt(px(8.))
                .gap(px(10.))
                .child(card1)
                .child(card2)
                .child(card3)
                .child(card4)
        } else {
            v_flex()
                .w_full()
                .pt(px(8.))
                .gap(px(12.))
                .child(h_flex().w_full().gap(px(12.)).child(card1).child(card2))
                .child(h_flex().w_full().gap(px(12.)).child(card3).child(card4))
        };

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
                            .max_w(px(640.))
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(px(14.))
                            .child(shale_strata_mark(40., p.primary, p.muted_foreground))
                            .child(
                                v_flex()
                                    .items_center()
                                    .gap(px(4.))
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
                                            .child("Local-first. Any model. Your keys stay in the OS keychain."),
                                    ),
                            )
                            .child(cards_grid)
                            .child(div().pt(px(8.)).w_full().child(preset_row)),
                    ),
            )
            .child(self.render_composer(window, cx))
    }
}
