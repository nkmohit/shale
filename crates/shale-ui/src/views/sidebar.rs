//! Left 240px collapsible sidebar with Shale strata brand mark, search, grouped threads, and cost meter.

use chrono::{Duration, Utc};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px, relative,
};
use shale_core::{AppCommand, ConversationSummary};

use crate::state::{AppMode, SettingsTab, relative_time_short};
use crate::theme::{
    ShalePalette, focus_ring_shadow, format_usd, kbd_chip, platform_shortcut, shale_strata_mark,
    tabular_mono_features,
};
use crate::views::ShaleRootView;

impl ShaleRootView {
    pub(crate) fn render_sidebar(
        &self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let compact = self.state.compact_density;
        let row_h = if compact { px(24.) } else { px(30.) };
        let folder_h = if compact { px(24.) } else { px(28.) };
        let section_pt = if compact { px(10.) } else { px(14.) };
        let active_bar_top = if compact { px(4.) } else { px(6.) };
        let active_bar_h = if compact { px(16.) } else { px(18.) };

        if self.state.sidebar_collapsed {
            return v_flex()
                .id("shale-sidebar-collapsed")
                .test_support()
                .aria_label("Sidebar collapsed")
                .w(px(48.))
                .h_full()
                .flex_shrink_0()
                .bg(p.surface)
                .border_r_1()
                .border_color(p.border)
                .py(px(10.))
                .items_center()
                .justify_between()
                .child(
                    v_flex()
                        .gap(px(10.))
                        .items_center()
                        .child(shale_strata_mark(16., p.primary, p.muted_foreground))
                        .child(
                            Button::new("rail-new-chat")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .accessibility_label("New chat")
                                .tooltip("New chat")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.create_new_chat(window, cx);
                                })),
                        )
                        .child(
                            Button::new("rail-search")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Search)
                                .accessibility_label("Search all chats")
                                .tooltip("Search all chats")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_global_search(window, cx);
                                })),
                        )
                        .child(
                            Button::new("rail-arena")
                                .ghost()
                                .xsmall()
                                .icon(IconName::LayoutDashboard)
                                .accessibility_label("Arena mode")
                                .tooltip("Arena mode")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_mode(AppMode::Arena, window, cx);
                                })),
                        ),
                )
                .child(
                    Button::new("rail-settings")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Settings)
                        .accessibility_label("Settings")
                        .tooltip("Settings")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_mode(AppMode::Settings, window, cx);
                        })),
                )
                .into_any_element();
        }

        let query = self.state.sidebar_search_query.trim().to_lowercase();
        let active_id = self.state.active_tree.as_ref().map(|t| t.conversation().id);
        let streaming_conv_id = if self.state.is_streaming() {
            active_id
        } else {
            None
        };

        let filtered: Vec<&ConversationSummary> = self
            .state
            .conversations
            .iter()
            .filter(|c| query.is_empty() || c.title.to_lowercase().contains(&query))
            .collect();

        let now = Utc::now();
        let mut pinned = Vec::new();
        let mut foldered = Vec::new();
        let mut today = Vec::new();
        let mut yesterday = Vec::new();
        let mut earlier = Vec::new();

        for conv in filtered {
            if conv.pinned {
                pinned.push(conv);
            } else if conv.folder_id.is_some() {
                foldered.push(conv);
            } else {
                let age = now - conv.updated_at;
                if age < Duration::hours(24) {
                    today.push(conv);
                } else if age < Duration::hours(48) {
                    yesterday.push(conv);
                } else {
                    earlier.push(conv);
                }
            }
        }

        // Single 12px left edge across brand, search, section labels, folders, and thread rows.
        let render_section_label = |label: &'static str| {
            div()
                .px(px(12.))
                .pt(section_pt)
                .pb(px(4.))
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.tertiary)
                .whitespace_nowrap()
                .child(label)
        };

        let focused_index = self.state.sidebar_focused_index;

        let render_row =
            |conv: &ConversationSummary, row_idx: usize, is_today: bool, cx: &mut Context<Self>| {
                let conv_id = conv.id;
                let is_active = active_id == Some(conv_id);
                let is_kbd_focused = focused_index == Some(row_idx);
                let is_streaming = streaming_conv_id == Some(conv_id);
                let rel = relative_time_short(conv.updated_at);
                let title = conv.title.clone();

                div()
                    .id(gpui_kit::SharedString::from(format!(
                        "sidebar-thread-{row_idx}"
                    )))
                    .test_support()
                    .aria_label(title.clone())
                    .relative()
                    .cursor_pointer()
                    .h(row_h)
                    .mx(px(6.))
                    .px(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if is_kbd_focused {
                        p.primary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .when(is_kbd_focused, |this| this.shadow(focus_ring_shadow(p)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .when(is_active, |this| {
                        this.bg(p.elevated)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!is_active && is_kbd_focused, |this| {
                        this.bg(p.sidebar_hover).text_color(p.foreground)
                    })
                    .when(!is_active && !is_kbd_focused, |this| {
                        this.text_color(if is_today {
                            p.foreground
                        } else {
                            p.muted_foreground
                        })
                        .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.state.mode = AppMode::Chat;
                        this.state.sidebar_focused_index = Some(row_idx);
                        this.emit_command(AppCommand::SelectConversation {
                            conversation_id: conv_id,
                        });
                        if this.state.active_tree.as_ref().map(|t| t.conversation().id)
                            != Some(conv_id)
                        {
                            this.state.highlighted_message_id = None;
                        }
                        let _ = window;
                        cx.notify();
                    }))
                    .when(is_active, |this| {
                        this.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(active_bar_top)
                                .w(px(3.))
                                .h(active_bar_h)
                                .rounded_full()
                                .bg(p.primary),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .child(title),
                    )
                    .child(if is_streaming {
                        div()
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(p.primary)
                            .flex_shrink_0()
                            .into_any_element()
                    } else {
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono.clone())
                            .font_features(tabular_mono_features())
                            .text_color(p.tertiary)
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .child(rel)
                            .into_any_element()
                    })
            };

        let mut list_content = v_flex().w_full().pb(px(12.));
        let mut flat_idx = 0usize;

        if !pinned.is_empty() {
            list_content = list_content.child(render_section_label("PINNED"));
            for conv in pinned {
                list_content = list_content.child(render_row(conv, flat_idx, true, cx));
                flat_idx += 1;
            }
        }

        if !self.state.folders.is_empty() && !foldered.is_empty() {
            list_content = list_content.child(render_section_label("FOLDERS"));
            for folder in &self.state.folders {
                let folder_id = folder.id;
                let items: Vec<&ConversationSummary> = foldered
                    .iter()
                    .copied()
                    .filter(|c| c.folder_id == Some(folder_id))
                    .collect();
                if items.is_empty() {
                    continue;
                }
                let collapsed = self.state.collapsed_folders.contains(&folder_id);
                let count = items.len();
                let folder_name = folder.name.clone();
                list_content = list_content.child(
                    div()
                        .id(("sidebar-folder", folder_id.as_uuid().as_u128() as usize))
                        .cursor_pointer()
                        .h(folder_h)
                        .mx(px(6.))
                        .px(px(6.))
                        .rounded(px(6.))
                        .hover(|s| s.bg(p.sidebar_hover))
                        .flex()
                        .items_center()
                        .justify_between()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.state.collapsed_folders.remove(&folder_id) {
                                this.state.collapsed_folders.insert(folder_id);
                            }
                            cx.notify();
                        }))
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .min_w_0()
                                .child(
                                    Icon::new(if collapsed {
                                        IconName::Folder
                                    } else {
                                        IconName::FolderOpen
                                    })
                                    .xsmall()
                                    .text_color(p.muted_foreground),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(p.foreground)
                                        .truncate()
                                        .child(folder_name),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .font_family(mono.clone())
                                .font_features(tabular_mono_features())
                                .text_color(p.tertiary)
                                .whitespace_nowrap()
                                .flex_shrink_0()
                                .child(format!("{count}")),
                        ),
                );
                if !collapsed {
                    for conv in items {
                        list_content = list_content.child(
                            div()
                                .pl(px(10.))
                                .child(render_row(conv, flat_idx, true, cx)),
                        );
                        flat_idx += 1;
                    }
                }
            }
        }

        if !today.is_empty() {
            list_content = list_content.child(render_section_label("TODAY"));
            for conv in today {
                list_content = list_content.child(render_row(conv, flat_idx, true, cx));
                flat_idx += 1;
            }
        }

        if !yesterday.is_empty() {
            list_content = list_content.child(render_section_label("YESTERDAY"));
            for conv in yesterday {
                list_content = list_content.child(render_row(conv, flat_idx, false, cx));
                flat_idx += 1;
            }
        }

        if !earlier.is_empty() {
            list_content = list_content.child(render_section_label("EARLIER"));
            for conv in earlier {
                list_content = list_content.child(render_row(conv, flat_idx, false, cx));
                flat_idx += 1;
            }
        }

        let spend = self.state.displayed_cost_summary().total_cost_usd;
        let budget = self.state.monthly_budget_usd.max(1.0);
        let ratio = (spend / budget).clamp(0.04, 1.0) as f32;

        v_flex()
            .id("shale-sidebar")
            .test_support()
            .aria_label("Conversation sidebar")
            .w(px(240.))
            .h_full()
            .flex_shrink_0()
            .bg(p.surface)
            .border_r_1()
            .border_color(p.border)
            .child(
                // Brand header (40px + bottom hairline matching Inspector!)
                h_flex()
                    .h(px(40.))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(shale_strata_mark(14., p.primary, p.muted_foreground))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.foreground)
                                    .whitespace_nowrap()
                                    .child("Shale"),
                            ),
                    )
                    .child(
                        Button::new("sidebar-new-chat")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .accessibility_label("New chat")
                            .tooltip("New chat")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_new_chat(window, cx);
                            })),
                    ),
            )
            .child(
                // Search input locked to the same 12px left edge
                div()
                    .px(px(12.))
                    .pt(px(8.))
                    .pb(px(6.))
                    .flex_shrink_0()
                    .child(
                        Input::new(&self.sidebar_search_input)
                            .id("sidebar-search")
                            .small()
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(p.tertiary))
                            .suffix(kbd_chip(platform_shortcut("⌘⇧F", "Ctrl+Shift+F"), cx))
                            .aria_label("Filter conversations"),
                    ),
            )
            .child(
                // Scrollable conversation list
                div().flex_1().min_h_0().w_full().overflow_hidden().child(
                    v_flex()
                        .id("sidebar-thread-scroll")
                        .size_full()
                        .overflow_y_scrollbar()
                        .child(list_content),
                ),
            )
            .child(
                // Footer monthly spend meter + Settings button
                h_flex()
                    .h(px(60.))
                    .px(px(12.))
                    .pt(px(8.))
                    .pb(px(12.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .flex_shrink_0()
                    .child(
                        v_flex()
                            .id("sidebar-cost-meter")
                            .cursor_pointer()
                            .flex_1()
                            .min_w_0()
                            .gap(px(4.))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.state.settings_tab = SettingsTab::UsageCost;
                                this.set_mode(AppMode::Settings, window, cx);
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.tertiary)
                                            .whitespace_nowrap()
                                            .child("This month"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_family(mono)
                                            .font_features(tabular_mono_features())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .whitespace_nowrap()
                                            .child(format_usd(spend)),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(3.))
                                    .rounded_full()
                                    .bg(p.border_subtle)
                                    .overflow_hidden()
                                    .child(div().h_full().w(relative(ratio)).bg(p.primary)),
                            ),
                    )
                    .child(
                        Button::new("sidebar-settings")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Settings)
                            .accessibility_label("Open Settings")
                            .tooltip("Settings")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_mode(AppMode::Settings, window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}
