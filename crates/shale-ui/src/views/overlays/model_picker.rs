//! The model picker: row sizes and drawing.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Pixels, SharedString, Size, Styled as _, Window, div, prelude::*, px, size,
};
use shale_core::ProviderId;

use crate::model_picker::{ModelPickerMatches, ModelPickerRow};
use crate::state::{ModelPickerOption, ModelPickerTarget};
use crate::theme::{ShalePalette, kbd_chip, popover_shadow, provider_dot, tabular_mono_features};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

impl ShaleRootView {
    /// Returns the height of every row of `matches` and their sum, computed once per result.
    fn model_picker_row_sizes(
        &mut self,
        matches: &Arc<ModelPickerMatches>,
    ) -> (Rc<Vec<Size<Pixels>>>, Pixels) {
        if let Some(cached) = &self.model_picker_row_sizes
            && Arc::ptr_eq(&cached.matches, matches)
        {
            return (Rc::clone(&cached.sizes), cached.total_height);
        }
        let mut total_height = px(0.);
        let sizes = Rc::new(
            matches
                .rows()
                .iter()
                .map(|&row| {
                    let height = model_picker_row_height(row);
                    total_height += height;
                    size(px(0.), height)
                })
                .collect::<Vec<_>>(),
        );
        self.model_picker_row_sizes = Some(ModelPickerRowSizes {
            matches: Arc::clone(matches),
            sizes: Rc::clone(&sizes),
            total_height,
        });
        (sizes, total_height)
    }

    pub(crate) fn render_model_picker(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let target = self
            .state
            .model_picker_target
            .unwrap_or(ModelPickerTarget::ActiveChat);
        let matches = self.model_picker_matches(cx);

        let (current_pid, current_provider, current_model_id, heading): (_, _, _, SharedString) =
            match target {
                ModelPickerTarget::ActiveChat => {
                    let model = self.state.composer_model();
                    (
                        model.provider_id,
                        model.provider,
                        model.model_id,
                        SharedString::new_static("Select Model"),
                    )
                }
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
                        format!("Arena Slot {} · Model", slot_idx + 1).into(),
                    )
                }
            };

        let results = if matches.is_empty() {
            v_flex()
                .id("model-picker-empty-state")
                .test_support()
                .a11y_static_text("No matching models")
                .py(px(34.))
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
                )
                .into_any_element()
        } else {
            let (row_sizes, rows_height) = self.model_picker_row_sizes(&matches);
            let shown = Arc::clone(&matches);
            let rows = v_virtual_list(
                cx.entity(),
                "model-picker-results-scroll",
                row_sizes,
                move |this, range, window, cx| {
                    let selected = this
                        .state
                        .model_picker_selected
                        .min(shown.len().saturating_sub(1));
                    shown.rows()[range]
                        .iter()
                        .filter_map(|&row| {
                            let opt = shown.option_in(row)?;
                            Some(match row {
                                ModelPickerRow::Group { group, .. } => {
                                    render_model_picker_group(group, opt, cx).into_any_element()
                                }
                                ModelPickerRow::Option { position, .. } => {
                                    if position == selected {
                                        this.note_model_picker_mark_drawn(window, cx);
                                    }
                                    let is_active = opt.provider == current_provider
                                        && opt.model_id == current_model_id
                                        && (opt.provider_id == current_pid
                                            || current_pid.is_none()
                                            || (opt.provider_id.is_none()
                                                && current_pid == Some(ProviderId::UNRESOLVED)));
                                    render_model_picker_option(
                                        &shown,
                                        position,
                                        opt,
                                        position == selected,
                                        is_active,
                                        cx,
                                    )
                                    .into_any_element()
                                }
                            })
                        })
                        .collect()
                },
            )
            .track_scroll(&self.model_picker_scroll)
            .py(px(MODEL_PICKER_LIST_PADDING));
            div()
                .id("model-picker-results")
                .test_support()
                .role(gpui_kit::Role::ListBox)
                .aria_label("Models")
                .relative()
                .w_full()
                .h((rows_height + px(2. * MODEL_PICKER_LIST_PADDING))
                    .min(px(MODEL_PICKER_LIST_MAX_HEIGHT)))
                .overflow_hidden()
                .child(rows)
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.model_picker_scroll)
                            .id("model-picker-scrollbar")
                            .viewport_from_layout(),
                    ),
                )
                .into_any_element()
        };

        let count_label = crate::state::format_model_count(matches.len());

        div()
            .id("model-picker-backdrop")
            .test_support()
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
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("model-picker-popover")
                    .role(AccessRole::Dialog)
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
                                    Input::new(self.model_picker_input())
                                        .id("model-picker-search-input")
                                        .appearance(false)
                                        .aria_label("Filter models or providers"),
                                ),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(results)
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
                    )
                    .focus_trap("model-picker-popover", &self.dialog_overlay_focus),
            )
    }
}

/// Whether the user has been shown the highlighted model of the picker since it last changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModelPickerMark {
    Shown,
    /// The user moved it, or opened or filtered the list. The next frame scrolls to it.
    Moved,
    /// Its model disappeared and another one took its place. The next frame scrolls to it, and
    /// until then the user cannot know which model Return would pick.
    Replaced,
}

/// Row heights of one [`ModelPickerMatches`] and their sum, kept between redraws.
pub(crate) struct ModelPickerRowSizes {
    matches: Arc<ModelPickerMatches>,
    sizes: Rc<Vec<Size<Pixels>>>,
    total_height: Pixels,
}

// The virtual list positions rows by these heights, so each row element is given its exact height.
const MODEL_PICKER_OPTION_HEIGHT: f32 = 36.;
const MODEL_PICKER_GROUP_HEIGHT: f32 = 34.;
/// The first heading needs no gap to a group above it.
const MODEL_PICKER_FIRST_GROUP_HEIGHT: f32 = 28.;
const MODEL_PICKER_LIST_PADDING: f32 = 6.;
const MODEL_PICKER_LIST_MAX_HEIGHT: f32 = 380.;

fn model_picker_row_height(row: ModelPickerRow) -> Pixels {
    px(match row {
        ModelPickerRow::Group { group: 0, .. } => MODEL_PICKER_FIRST_GROUP_HEIGHT,
        ModelPickerRow::Group { .. } => MODEL_PICKER_GROUP_HEIGHT,
        ModelPickerRow::Option { .. } => MODEL_PICKER_OPTION_HEIGHT,
    })
}

/// Distance from the top of the list's first row to the model at `position`.
pub(crate) fn model_picker_option_top(matches: &ModelPickerMatches, position: usize) -> Pixels {
    let row = matches.row_of(position).unwrap_or_default();
    matches
        .rows()
        .iter()
        .take(row)
        .fold(px(0.), |top, &row| top + model_picker_row_height(row))
}

/// Number of models Page Up and Page Down move by. One less than fits, for context.
pub(crate) fn model_picker_page_len(list_height: Pixels) -> usize {
    let fitting = (list_height / px(MODEL_PICKER_OPTION_HEIGHT)) as usize;
    fitting.saturating_sub(1).max(1)
}

fn render_model_picker_group(
    group_idx: usize,
    opt: &ModelPickerOption,
    cx: &Context<ShaleRootView>,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let (badge_color, badge_text) = if opt.is_configured {
        (p.success, p.success_on_tint)
    } else if opt.provider.is_local() {
        (p.tertiary, p.muted_foreground)
    } else {
        (p.warning, p.warning_on_tint)
    };
    h_flex()
        .id(SharedString::from(format!(
            "model-picker-group-{group_idx}"
        )))
        .test_support()
        .a11y_static_text(format!("{} · {}", opt.provider_label, opt.status_label))
        .w_full()
        .h_full()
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
                .font_family(cx.theme().mono_font_family.clone())
                .text_color(badge_text)
                .whitespace_nowrap()
                .child(opt.status_label),
        )
}

fn render_model_picker_option(
    matches: &Arc<ModelPickerMatches>,
    idx: usize,
    opt: &ModelPickerOption,
    is_highlighted: bool,
    is_active: bool,
    cx: &Context<ShaleRootView>,
) -> impl IntoElement {
    let p = ShalePalette::from_app(cx);
    let show_raw_id = opt.display_name != opt.model_id;
    let has_vision = opt.supports_vision == Some(true);
    let clicked_in = Arc::clone(matches);
    let option = div()
        .id(SharedString::from(format!("model-picker-option-{idx}")))
        .test_support()
        // GPUI reports nothing about an element that has no role.
        .role(gpui_kit::Role::ListBoxOption)
        .aria_label(format!(
            "{} · {} · {}{}{}",
            opt.display_name,
            opt.provider_label,
            opt.status_label,
            if has_vision { " · Vision" } else { "" },
            if opt.supports_image_output {
                " · Image"
            } else {
                ""
            }
        ))
        .aria_selected(is_highlighted)
        .when(is_highlighted, |this| this.aria_active_descendant())
        .when(is_active, |this| this.aria_description("Current model"))
        // Only visible rows exist, so assistive technology cannot count them itself.
        .aria_position_in_set(idx + 1)
        .aria_size_of_set(matches.len())
        .cursor_pointer()
        .h_full()
        .px(px(10.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .when(is_highlighted, |el| el.bg(p.sidebar_hover))
        .hover(|s| s.bg(p.sidebar_hover))
        .on_click(cx.listener(move |this, _, window, cx| {
            if let Some(opt) = clicked_in.option_at(idx) {
                this.apply_model_picker_option(opt, window, cx);
            }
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
                            .font_family(cx.theme().mono_font_family.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.tertiary)
                            .truncate()
                            .child(opt.model_id.clone()),
                    )
                }),
        )
        .child(
            h_flex()
                .gap(px(6.))
                .items_center()
                .flex_shrink_0()
                .when(has_vision, |row| {
                    row.child(
                        div()
                            .id(SharedString::from(format!("model-picker-vision-{idx}")))
                            .test_support()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(p.primary.opacity(0.12))
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.primary)
                            .whitespace_nowrap()
                            .child("Vision"),
                    )
                })
                .when(opt.supports_image_output, |row| {
                    row.child(
                        div()
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.muted_foreground)
                            .child("Image"),
                    )
                })
                .when(is_active, |row| {
                    row.child(Icon::new(IconName::Check).xsmall().text_color(p.primary))
                }),
        );
    // The list lays rows out on their own, where a margin on the row itself would be ignored.
    div().w_full().h_full().px(px(8.)).child(option)
}
