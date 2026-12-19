//! Model Picker modal overlay renderer (Chat, Quick Ask, and Arena columns).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{ProviderId, ProviderKind};

use crate::state::ModelPickerTarget;
use crate::theme::{ShalePalette, kbd_chip, popover_shadow, provider_dot, tabular_mono_features};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_model_picker(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let target = self
            .state
            .model_picker_target
            .unwrap_or(ModelPickerTarget::ActiveChat);
        let query = self.model_picker_input.read(cx).value().to_string();
        let filtered = self.state.filtered_model_picker_options(&query);
        let selected_idx = if filtered.is_empty() {
            0
        } else {
            self.state.model_picker_selected.min(filtered.len() - 1)
        };

        let (current_pid, current_provider, current_model_id, heading) = match target {
            ModelPickerTarget::ActiveChat => (
                self.state.active_provider_id,
                self.state.active_provider,
                self.state.active_model_id.clone(),
                "Select Model".to_owned(),
            ),
            ModelPickerTarget::ArenaSlot(slot_idx) => {
                let current_targets = self.state.resolved_arena_targets();
                let (pid, kind, mid) = current_targets
                    .get(slot_idx)
                    .map(|t| (t.provider_id, t.provider_kind, t.model_id.clone()))
                    .unwrap_or_else(|| {
                        (
                            self.state.active_provider_id,
                            self.state.active_provider,
                            self.state.active_model_id.clone(),
                        )
                    });
                (
                    pid,
                    kind,
                    mid,
                    format!("Arena Slot {} · Model", slot_idx + 1),
                )
            }
        };

        let mut list = v_flex().w_full().py(px(6.));
        let mut last_group: Option<(Option<ProviderId>, ProviderKind, String)> = None;
        let mut group_idx = 0usize;

        if filtered.is_empty() {
            list = list.child(
                v_flex()
                    .id("model-picker-empty-state")
                    .test_support()
                    .aria_label("No matching models")
                    .py(px(28.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child("No matching models."),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Try another model name, provider, or status."),
                    ),
            );
        } else {
            for (idx, opt) in filtered.iter().enumerate() {
                let group_key = (opt.provider_id, opt.provider, opt.provider_label.clone());
                if last_group.as_ref() != Some(&group_key) {
                    let badge_color = if opt.is_configured {
                        p.success
                    } else if opt.provider.is_local() {
                        p.tertiary
                    } else {
                        p.warning
                    };
                    list = list.child(
                        h_flex()
                            .id(SharedString::from(format!(
                                "model-picker-group-{group_idx}"
                            )))
                            .test_support()
                            .aria_label(format!("{} · {}", opt.provider_label, opt.status_label))
                            .px(px(14.))
                            .pt(px(if group_idx == 0 { 4. } else { 10. }))
                            .pb(px(4.))
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(provider_dot(opt.provider, cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.muted_foreground)
                                            .child(opt.provider_label.to_uppercase()),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(badge_color.opacity(0.12))
                                    .border_1()
                                    .border_color(badge_color.opacity(0.35))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .text_color(badge_color)
                                    .whitespace_nowrap()
                                    .child(opt.status_label),
                            ),
                    );
                    last_group = Some(group_key);
                    group_idx += 1;
                }

                let is_highlighted = idx == selected_idx;
                let is_active = opt.provider == current_provider
                    && opt.model_id == current_model_id
                    && (opt.provider_id == current_pid || current_pid.is_none());
                let opt_cloned = opt.clone();
                let show_raw_id = opt.display_name != opt.model_id;

                list = list.child(
                    div()
                        .id(SharedString::from(format!("model-picker-option-{idx}")))
                        .test_support()
                        .aria_label(format!(
                            "{} · {} · {}",
                            opt.display_name, opt.provider_label, opt.status_label
                        ))
                        .cursor_pointer()
                        .h(px(36.))
                        .mx(px(8.))
                        .px(px(10.))
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .when(is_highlighted, |el| el.bg(p.sidebar_hover))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_model_picker_option(&opt_cloned, window, cx);
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(if is_active || is_highlighted {
                                            FontWeight::SEMIBOLD
                                        } else {
                                            FontWeight::MEDIUM
                                        })
                                        .text_color(if opt.is_configured {
                                            p.foreground
                                        } else {
                                            p.muted_foreground
                                        })
                                        .truncate()
                                        .child(opt.display_name.clone()),
                                )
                                .when(show_raw_id, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(11.))
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.tertiary)
                                            .truncate()
                                            .child(opt.model_id.clone()),
                                    )
                                }),
                        )
                        .child(h_flex().gap(px(6.)).items_center().flex_shrink_0().when(
                            is_active,
                            |row| {
                                row.child(Icon::new(IconName::Check).xsmall().text_color(p.primary))
                            },
                        )),
                );
            }
        }

        let count_label = crate::state::format_model_count(filtered.len());

        div()
            .id("model-picker-backdrop")
            .test_support()
            .aria_label(heading.clone())
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(72.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_model_picker(window, cx);
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("model-picker-popover")
                    .test_support()
                    .aria_label(heading.clone())
                    .w_full()
                    .max_w(px(540.))
                    .mx(px(16.))
                    .rounded(px(12.))
                    .bg(p.popover)
                    .border_1()
                    .border_color(p.border)
                    .shadow(popover_shadow(p))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .h(px(34.))
                            .px(px(14.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_family(mono)
                                    .font_features(tabular_mono_features())
                                    .text_color(p.muted_foreground)
                                    .child(count_label),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(44.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(
                                Icon::new(IconName::Search)
                                    .small()
                                    .text_color(p.muted_foreground),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.model_picker_input)
                                        .id("model-picker-search-input")
                                        .appearance(false)
                                        .aria_label("Filter models or providers"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        div().max_h(px(380.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("model-picker-results-scroll")
                                .max_h(px(380.))
                                .overflow_y_scrollbar()
                                .child(list),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .bg(p.surface)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .items_center()
                                    .child(kbd_chip("↑↓", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("navigate"),
                                    )
                                    .child(kbd_chip("↵", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("select"),
                                    )
                                    .child(kbd_chip("Esc", cx))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("close"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .child("Grouped by provider"),
                            ),
                    ),
            )
    }
}
