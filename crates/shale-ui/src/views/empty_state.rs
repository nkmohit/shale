//! Compact empty-conversation welcome: header, quick actions, and preset chips.
//!
//! Density follows Zed's panel chrome and the official GPUI examples:
//! `hello_world` (centered column, `gap_3`), the gpui.rs card (`px_3` `py_2` `gap_3`
//! `rounded_md` hover fill), `active_state_bug` (pressed fill), `focus_visible`
//! (keyboard border), and gpui-kit `EmptyHeader`. Shortcut text lives in tooltips.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::empty::{EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px, relative,
};

use crate::i18n::Translate as _;
use crate::state::{AppMode, SettingsTab, short_preset_label};
use crate::theme::{ShalePalette, UiFontScale, platform_shortcut, shale_strata_mark, text_tooltip};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

type CardClickHandler = Box<dyn Fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>)>;

impl ShaleRootView {
    pub(crate) fn render_empty_state(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let ui = UiFontScale::from_app(cx);
        let l = self.state.language;
        let ollama_detected = self.state.local_ollama_detected;
        let online_local_count = self
            .state
            .discovered_runtimes
            .iter()
            .filter(|r| r.online)
            .count();
        let any_local_online = ollama_detected || online_local_count > 0;
        let local_desc = if online_local_count > 0 {
            l.t_with(
                "empty-local-online",
                &[("count", online_local_count.into())],
            )
        } else if ollama_detected {
            l.t("empty-local-ollama")
        } else {
            l.t("empty-local-discover")
        };

        let presets = self.state.presets.clone();
        let center_w = self.estimated_center_width(window);
        let stack_cards = center_w < 620.0;

        let quick_card = |id: &'static str,
                          icon: IconName,
                          title: SharedString,
                          desc: SharedString,
                          shortcut: Option<&'static str>,
                          status_dot: bool,
                          on_click: CardClickHandler,
                          cx: &mut Context<Self>| {
            let hint = match shortcut {
                Some(shortcut) => Some(shortcut.into()),
                None => status_dot.then(|| l.t("empty-local-online-hint")),
            };
            let tip = match hint {
                Some(hint) => l.t_with(
                    "name-with-hint",
                    &[
                        ("name", title.as_ref().into()),
                        ("hint", hint.as_ref().into()),
                    ],
                ),
                None => title.clone(),
            };
            h_flex()
                .id(id)
                .role(AccessRole::Button)
                .test_support()
                .aria_label(title.clone())
                .cursor_pointer()
                .tab_index(0)
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(p.background)
                .border_1()
                .border_color(p.border)
                .hover(|s| s.bg(p.sidebar_hover).border_color(p.input_border))
                .active(|s| s.bg(p.elevated))
                .focus_visible(|s| s.border_color(p.primary))
                .tooltip(text_tooltip(tip))
                .on_click(cx.listener(move |this, _, window, cx| {
                    on_click(this, window, cx);
                }))
                .child(
                    div()
                        .size(px(24.))
                        .rounded_md()
                        .bg(p.primary.opacity(0.12))
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(Icon::new(icon).xsmall().text_color(p.primary)),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(
                            h_flex()
                                .items_center()
                                .gap(px(6.))
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        // Translated titles can be longer than the card, so wrap.
                                        .min_w_0()
                                        .child(title),
                                )
                                .when(status_dot, |this| {
                                    this.child(
                                        div()
                                            .id(SharedString::from(format!("{id}-dot")))
                                            .test_support()
                                            .a11y_static_text(l.t("online"))
                                            .size(px(6.))
                                            .rounded_full()
                                            .bg(p.success)
                                            .flex_shrink_0(),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("{id}-desc")))
                                .test_support()
                                .a11y_static_text(desc.clone())
                                .text_size(ui.px(12.))
                                .text_color(p.muted_foreground)
                                .line_height(ui.px(16.))
                                .child(desc),
                        ),
                )
        };

        let card_import = quick_card(
            "empty-card-import",
            IconName::Inbox,
            l.t("empty-import"),
            l.t("empty-import-desc"),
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
            l.t("empty-local"),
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
            l.t("empty-arena"),
            l.t("empty-arena-desc"),
            Some(platform_shortcut("⌘⇧A", "Ctrl+Shift+A")),
            false,
            Box::new(|this, window, cx| {
                this.set_mode(AppMode::Arena, window, cx);
            }),
            cx,
        );

        let mut preset_row = h_flex().gap_2().flex_wrap().justify_center();
        for preset in presets.into_iter().take(5) {
            let preset_id = preset.id;
            let is_active = self.state.is_preset_active(preset_id);
            let slot_label = preset.hotkey_slot.map(|s| {
                if cfg!(target_os = "macos") {
                    format!("⌘{s}")
                } else {
                    format!("Ctrl+{s}")
                }
            });
            let name = short_preset_label(&preset.name);
            let tip = match &slot_label {
                Some(slot) => format!("{name} ({slot})"),
                None => name.clone(),
            };
            let preset_clone = preset;

            preset_row = preset_row.child(
                div()
                    .id(("empty-preset", preset_id.as_uuid().as_u128() as usize))
                    .a11y_toggle_button(is_active)
                    .aria_label(format!("Use preset {name}"))
                    .test_support()
                    .cursor_pointer()
                    .tab_index(0)
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_sm()
                    .border_1()
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .tooltip(text_tooltip(tip))
                    .when(is_active, |this| {
                        this.bg(p.primary.opacity(0.14))
                            .border_color(p.primary.opacity(0.45))
                            .text_color(p.primary_on_tint)
                    })
                    .when(!is_active, |this| {
                        this.bg(p.background)
                            .border_color(p.border)
                            .text_color(p.muted_foreground)
                            .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                            .active(|s| s.bg(p.elevated))
                    })
                    .focus_visible(|s| s.border_color(p.primary))
                    .flex()
                    .items_center()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_preset_and_sync(&preset_clone, window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .child(name),
                    ),
            );
        }

        let cards_row = if stack_cards {
            v_flex()
                .w_full()
                .gap_3()
                .child(card_import)
                .child(card_local)
                .child(card_arena)
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .gap_3()
                .items_stretch()
                .child(card_import)
                .child(card_local)
                .child(card_arena)
                .into_any_element()
        };

        let (composer, floating) = self.render_composer(window, cx);
        v_flex()
            .on_children_prepainted(self.fit_composer_to_column())
            .id("shale-empty-state")
            .role(AccessRole::Region)
            .test_support()
            .aria_label(l.t("empty-label"))
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(p.background)
            .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| {
                style
                    .bg(p.primary.opacity(0.05))
                    .border_2()
                    .border_color(p.primary.opacity(0.65))
            })
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, _, cx| {
                this.handle_dropped_paths(paths.paths().to_vec(), cx);
            }))
            .child(
                div()
                    .id("empty-state-scroll")
                    .test_support()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .id("empty-state-scroll-content")
                            .size_full()
                            .overflow_y_scrollbar()
                            .px_4()
                            .child(
                                v_flex()
                                    .w_full()
                                    .min_h(relative(1.0))
                                    .items_center()
                                    .child(div().flex_1().min_h(px(16.)))
                                    .child(
                                        v_flex()
                                            .id("empty-state-hero")
                                            .test_support()
                                            .max_w(px(640.))
                                            .w_full()
                                            .min_w_0()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                div()
                                                    .id("empty-state-header")
                                                    .test_support()
                                                    .w_full()
                                                    .flex()
                                                    .justify_center()
                                                    .child(
                                                        EmptyHeader::new()
                                                            .media(EmptyMedia::new().child(
                                                                shale_strata_mark(
                                                                    28.,
                                                                    p.primary,
                                                                    p.muted_foreground,
                                                                ),
                                                            ))
                                                            .title(
                                                                EmptyTitle::new()
                                                                    .text_size(ui.px(15.))
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .child(l.t("empty-title")),
                                                            )
                                                            .description({
                                                                // The warning that keys are not saved
                                                                // stays in English: its exact meaning
                                                                // matters, and no speaker of the other
                                                                // languages has checked them.
                                                                let empty_desc =
                                                                    if self.state.secret_store_volatile {
                                                                        self.state.empty_state_description().into()
                                                                    } else {
                                                                        l.t("empty-subtitle")
                                                                    };
                                                                EmptyDescription::new()
                                                                    .text_center()
                                                                    .when(
                                                                        self.state
                                                                            .secret_store_volatile,
                                                                        |d| {
                                                                            d.child(
                                                                                h_flex().justify_center().child(
                                                                                    Icon::new(IconName::TriangleAlert)
                                                                                        .small()
                                                                                        .text_color(p.warning),
                                                                                ),
                                                                            )
                                                                        },
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .id("empty-state-description")
                                                                            .test_support()
                                                                            .a11y_static_text(empty_desc.clone())
                                                                            .child(empty_desc),
                                                                    )
                                                            }),
                                                    ),
                                            )
                                            .child(cards_row)
                                            .child(preset_row),
                                    )
                                    .child(div().flex_1().min_h(px(16.))),
                            ),
                    )
                    .children(floating),
            )
            .children(self.render_elicitation_card(cx))
            .child(composer)
    }
}
