//! The search in all chats.

use gpui_kit::TestSupportExt as _;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, Role, SNIPPET_CLOSE, SNIPPET_OPEN, SearchHit, SearchHitSource};

use crate::state::{AppMode, relative_time_short, search_hit_has_code};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, count_label, kbd_chip, popover_shadow,
    tabular_mono_features,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::approval_keys::ApprovalKeyGuard;
use crate::views::{ShaleRootView, keyed_focus_handle};

impl ShaleRootView {
    pub(crate) fn move_global_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.state.filtered_search_hits().len();
        if len == 0 {
            self.state.global_search_selected = 0;
            return;
        }
        let cur = self.state.global_search_selected.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.state.global_search_selected = next;
        cx.notify();
    }

    pub(crate) fn open_selected_global_search_hit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.state.global_search_open {
            return;
        }
        let hits = self.state.filtered_search_hits();
        if hits.is_empty() {
            return;
        }
        let idx = self.state.global_search_selected.min(hits.len() - 1);
        if let Some(hit) = hits.get(idx).cloned() {
            // The composer gets the focus, and a held key would send the draft it shows.
            ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
            self.jump_to_search_hit(&hit, window, cx);
        }
    }

    pub(crate) fn jump_to_search_hit(
        &mut self,
        hit: &SearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.jump_to_search_target(hit.conversation_id, hit.message_id, window, cx);
    }

    pub(crate) fn jump_to_search_target(
        &mut self,
        conv_id: shale_core::ConversationId,
        msg_id: Option<shale_core::MessageId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.global_search_open = false;
        self.state.mode = AppMode::Chat;
        self.state.highlighted_message_id = msg_id;
        self.state.pending_scroll_message_id = msg_id;
        self.discard_dictation_when_leaving_chat(Some(conv_id));
        self.state.pending_create_request_id = None;
        if let Some(msg_id) = msg_id {
            // Rows exist only for the active branch, but search also returns messages on inactive
            // ones. When the conversation is not loaded yet, `ConversationLoaded` settles this.
            let loaded_tree = self
                .state
                .active_tree
                .as_ref()
                .filter(|tree| tree.conversation().id == conv_id);
            let known_message = loaded_tree.is_some_and(|tree| tree.get(msg_id).is_some());
            let active_row = loaded_tree.and_then(|_| self.state.active_row_index(msg_id));
            self.state.pending_scroll_may_switch_branch = active_row.is_none();
            if known_message && active_row.is_none() {
                self.emit_command(AppCommand::RevealMessage {
                    conversation_id: conv_id,
                    message_id: msg_id,
                });
            } else {
                self.emit_command(AppCommand::SelectConversation {
                    conversation_id: conv_id,
                });
            }
            // The scroll target stays pending so that the reload keeps the highlight and position.
            if let Some(row_ix) = active_row {
                self.scroller.update(cx, |s, cx| {
                    s.scroll_to_item(row_ix, cx);
                });
            }
        } else {
            self.state.pending_scroll_may_switch_branch = false;
            self.emit_command(AppCommand::SelectConversation {
                conversation_id: conv_id,
            });
        }
        self.dialog_overlay_origin = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(crate) fn requery_global_search(&mut self) {
        if !self.state.search_query.trim().is_empty() {
            let query = self.state.search_query.clone();
            let cmd = self.state.begin_global_search(query, 50);
            self.emit_command(cmd);
        }
    }

    pub(crate) fn render_global_search(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let role_filter = self.state.global_search_role_filter;
        let has_code_only = self.state.global_search_has_code_only;
        let elapsed_ms = self.state.search_elapsed_ms;
        let search_query = self.state.search_query.clone();
        let hits = self.state.filtered_search_hits();
        let selected_hit = if hits.is_empty() {
            0
        } else {
            self.state.global_search_selected.min(hits.len() - 1)
        };

        let all_focus = keyed_focus_handle("focus-search-filter-all", window, cx);
        let user_focus = keyed_focus_handle("focus-search-filter-user", window, cx);
        let assistant_focus = keyed_focus_handle("focus-search-filter-assistant", window, cx);
        let code_focus = keyed_focus_handle("focus-search-filter-has-code", window, cx);
        // A pointer press toggles a filter without taking focus from the search input, so typing
        // and Enter (open the selected hit) keep working. Tab still reaches every pill.
        let keep_input_focus = |_: &MouseDownEvent, window: &mut Window, _: &mut App| {
            window.prevent_default();
        };

        let all_active = role_filter.is_none() && !has_code_only;
        let all_pill = div()
            .id("search-filter-all")
            .a11y_toggle_button(all_active)
            .test_support()
            .track_focus(&all_focus)
            .tab_index(0)
            .tab_stop(true)
            .on_mouse_down(MouseButton::Left, keep_input_focus)
            .shale_focus_ring(p)
            .aria_label("Filter all")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .rounded_full()
            .border_1()
            .whitespace_nowrap()
            .flex_shrink_0()
            .when(all_active, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary_on_tint)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!all_active, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .flex()
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                let changed = this.state.global_search_role_filter.is_some()
                    || this.state.global_search_has_code_only;
                this.state.global_search_role_filter = None;
                this.state.global_search_has_code_only = false;
                this.state.global_search_selected = 0;
                if changed {
                    this.requery_global_search();
                }
                cx.notify();
            }))
            .child("All");

        let role_pill = |id: &'static str,
                         label: &'static str,
                         target: Role,
                         focus: &FocusHandle,
                         cx: &mut Context<Self>| {
            let active = role_filter == Some(target);
            div()
                .id(id)
                .a11y_toggle_button(active)
                .test_support()
                .track_focus(focus)
                .tab_index(0)
                .tab_stop(true)
                .on_mouse_down(MouseButton::Left, keep_input_focus)
                .shale_focus_ring(p)
                .aria_label(format!("Filter {label}"))
                .cursor_pointer()
                .h(px(24.))
                .px(px(9.))
                .rounded_full()
                .border_1()
                .whitespace_nowrap()
                .flex_shrink_0()
                .when(active, |this| {
                    this.bg(p.primary.opacity(0.14))
                        .border_color(p.primary.opacity(0.45))
                        .text_color(p.primary_on_tint)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |this| {
                    this.bg(p.elevated)
                        .border_color(p.border_subtle)
                        .text_color(p.muted_foreground)
                        .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
                })
                .flex()
                .items_center()
                .text_size(px(11.5))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.state.global_search_role_filter =
                        if this.state.global_search_role_filter == Some(target) {
                            None
                        } else {
                            Some(target)
                        };
                    this.state.global_search_selected = 0;
                    this.requery_global_search();
                    cx.notify();
                }))
                .child(label)
        };

        let code_pill = h_flex()
            .id("search-filter-has-code")
            .a11y_toggle_button(has_code_only)
            .test_support()
            .track_focus(&code_focus)
            .tab_index(0)
            .tab_stop(true)
            .on_mouse_down(MouseButton::Left, keep_input_focus)
            .shale_focus_ring(p)
            .aria_label("Filter has code")
            .cursor_pointer()
            .h(px(24.))
            .px(px(9.))
            .gap(px(5.))
            .rounded_full()
            .border_1()
            .whitespace_nowrap()
            .flex_shrink_0()
            .when(has_code_only, |this| {
                this.bg(p.primary.opacity(0.14))
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.primary_on_tint)
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!has_code_only, |this| {
                this.bg(p.elevated)
                    .border_color(p.border_subtle)
                    .text_color(p.muted_foreground)
                    .hover(|s| s.bg(p.sidebar_hover).text_color(p.foreground))
            })
            .items_center()
            .text_size(px(11.5))
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.global_search_has_code_only = !this.state.global_search_has_code_only;
                this.state.global_search_selected = 0;
                this.requery_global_search();
                cx.notify();
            }))
            .child(
                Icon::new(IconName::SquareTerminal)
                    .xsmall()
                    .text_color(if has_code_only {
                        p.primary
                    } else {
                        p.muted_foreground
                    }),
            )
            .child("Has Code");

        let mut results = v_flex()
            .id("global-search-results")
            .role(AccessRole::ListBox)
            .aria_label("Search results")
            .w_full()
            .p(px(8.))
            .gap(px(6.));
        let incomplete_notice = self.state.search_incomplete_notice();
        if hits.is_empty() && incomplete_notice.is_some() {
            // The notice stands in for the empty-state message, which may be untrue.
        } else if hits.is_empty() {
            let has_filters = role_filter.is_some() || has_code_only;
            let trimmed_query = search_query.trim();
            let empty_state = if has_filters {
                let message = if trimmed_query.is_empty() {
                    "Type a word or phrase above to search with the current filters."
                } else {
                    "No messages match with the current filters."
                };
                v_flex()
                    .id("search-no-matches")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(message)
                    .px(px(20.))
                    .py(px(32.))
                    .w_full()
                    .gap(px(8.))
                    .items_center()
                    .text_center()
                    .child(
                        div()
                            .max_w_full()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child(message),
                    )
                    .child(
                        Button::new("search-clear-filters-btn")
                            .outline()
                            .xsmall()
                            .label("Clear filters")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.global_search_role_filter = None;
                                this.state.global_search_has_code_only = false;
                                this.state.global_search_selected = 0;
                                this.requery_global_search();
                                cx.notify();
                            })),
                    )
            } else if trimmed_query.is_empty() {
                v_flex()
                    .id("search-no-matches")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label("Search across all chats.")
                    .px(px(20.))
                    .py(px(32.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .text_center()
                    .child(
                        div()
                            .max_w_full()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child("Search across all chats."),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Type a word or phrase above to find matching messages."),
                    )
            } else {
                let message = format!("No messages match \"{trimmed_query}\".");
                v_flex()
                    .id("search-no-matches")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(message.clone())
                    .px(px(20.))
                    .py(px(32.))
                    .w_full()
                    .gap(px(4.))
                    .items_center()
                    .text_center()
                    .child(
                        div()
                            .max_w_full()
                            .line_clamp(2)
                            .text_ellipsis()
                            .text_size(px(13.))
                            .text_color(p.muted_foreground)
                            .child(message),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .text_size(px(11.5))
                            .text_color(p.tertiary)
                            .child("Try fewer or different words."),
                    )
            };
            results = results.child(empty_state);
        } else {
            for (idx, hit) in hits.iter().enumerate() {
                let is_selected = idx == selected_hit;
                let conv_id = hit.conversation_id;
                let msg_id = hit.message_id;
                let rel = relative_time_short(hit.created_at);
                let has_code = search_hit_has_code(hit, self.state.active_tree.as_ref());
                let is_title = hit.source == SearchHitSource::Title;
                let source_label = hit.source.badge_label();
                let role_label = match hit.role {
                    Role::User => "User",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Tool => "Tool",
                };
                let segments = parse_highlighted_snippet(&hit.snippet, &search_query);
                let text_len: usize = segments.iter().map(|(t, _)| t.len()).sum();
                let mut hit_description = if is_title {
                    let mut s = String::with_capacity(7 + text_len);
                    s.push_str("Title: ");
                    s
                } else if let Some(src) = source_label {
                    let mut s =
                        String::with_capacity(role_label.len() + 2 + src.len() + 2 + text_len);
                    s.push_str(role_label);
                    s.push_str(", ");
                    s.push_str(src);
                    s.push_str(": ");
                    s
                } else {
                    let mut s = String::with_capacity(role_label.len() + 2 + text_len);
                    s.push_str(role_label);
                    s.push_str(": ");
                    s
                };
                for (text, _) in &segments {
                    hit_description.push_str(text);
                }
                let (src_bg, src_fg, src_border) = if is_title {
                    (
                        p.primary.opacity(0.12),
                        p.primary_on_tint,
                        p.primary.opacity(0.32),
                    )
                } else {
                    (p.elevated, p.foreground, p.border)
                };
                let title: SharedString = hit.conversation_title.as_str().into();
                results = results.child(
                    v_flex()
                        .id(SharedString::from(format!("search-hit-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_description(hit_description)
                        .aria_selected(is_selected)
                        .when(is_selected, |this| this.aria_active_descendant())
                        .test_support()
                        .aria_label(title.clone())
                        .relative()
                        .cursor_pointer()
                        .pl(px(12.))
                        .pr(px(10.))
                        .py(px(10.))
                        .gap(px(5.))
                        .rounded(px(8.))
                        .bg(if is_selected { p.elevated } else { p.surface })
                        .border_1()
                        .border_color(if is_selected {
                            p.primary.opacity(0.45)
                        } else {
                            p.border_subtle
                        })
                        .hover(|s| s.bg(p.sidebar_hover).border_color(p.border))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.jump_to_search_target(conv_id, msg_id, window, cx);
                        }))
                        .when(is_selected, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left(px(3.))
                                    .top(px(8.))
                                    .bottom(px(8.))
                                    .w(px(3.))
                                    .rounded_full()
                                    .bg(p.primary),
                            )
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(px(13.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.foreground)
                                                .truncate()
                                                .child(title),
                                        )
                                        .when(!is_title, |this| {
                                            this.child(
                                                Tag::custom(
                                                    p.elevated,
                                                    p.muted_foreground,
                                                    p.border,
                                                )
                                                .outline()
                                                .small()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .whitespace_nowrap()
                                                        .child(role_label),
                                                ),
                                            )
                                        })
                                        .when_some(source_label, |this, src| {
                                            this.child(
                                                div()
                                                    .id(("search-hit-source", idx))
                                                    .test_support()
                                                    .child(
                                                        Tag::custom(src_bg, src_fg, src_border)
                                                            .outline()
                                                            .small()
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .whitespace_nowrap()
                                                                    .child(src),
                                                            ),
                                                    ),
                                            )
                                        })
                                        .when(!is_title && has_code, |this| {
                                            this.child(
                                                Tag::custom(
                                                    p.primary.opacity(0.12),
                                                    p.primary,
                                                    p.primary.opacity(0.32),
                                                )
                                                .outline()
                                                .small()
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .whitespace_nowrap()
                                                        .child("Code"),
                                                ),
                                            )
                                        }),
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
                                        .child(rel),
                                ),
                        )
                        .child(render_highlighted_snippet(segments, p)),
                );
            }
        }

        let hits_count_label: SharedString = format!(
            "{} · {elapsed_ms}ms",
            count_label(hits.len() as u64, "hit", "hits"),
        )
        .into();

        div()
            .id("shale-global-search")
            .test_support()
            .absolute()
            .inset_0()
            .bg(p.overlay_backdrop())
            .flex()
            .justify_center()
            .items_start()
            .pt(px(88.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.state.global_search_open = false;
                    this.restore_dialog_overlay_origin(window, cx);
                    // Otherwise whatever is behind the backdrop takes the restored focus.
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("global-search-card")
                    .role(AccessRole::Dialog)
                    .aria_label("Global search")
                    .w_full()
                    .max_w(px(740.))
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
                            .h(px(48.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .child(Icon::new(IconName::Search).small().text_color(p.primary))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(self.global_search_input())
                                        .id("global-search-input")
                                        .appearance(false)
                                        .aria_label("Search all chats"),
                                ),
                            )
                            .child(
                                div()
                                    .id("global-search-count")
                                    .test_support()
                                    .a11y_static_text(hits_count_label.clone())
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono)
                                    .font_features(tabular_mono_features())
                                    .text_color(p.tertiary)
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .child(hits_count_label),
                            )
                            .child(kbd_chip("Esc", cx)),
                    )
                    .child(
                        h_flex()
                            .px(px(14.))
                            .py(px(8.))
                            .gap(px(6.))
                            .border_b_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .flex_wrap()
                            .child(all_pill)
                            .child(role_pill(
                                "search-filter-user",
                                "User",
                                Role::User,
                                &user_focus,
                                cx,
                            ))
                            .child(role_pill(
                                "search-filter-assistant",
                                "Assistant",
                                Role::Assistant,
                                &assistant_focus,
                                cx,
                            ))
                            .child(code_pill),
                    )
                    .children(incomplete_notice.map(|notice| {
                        let notice: SharedString = notice.into();
                        div()
                            .id("search-incomplete-notice")
                            .test_support()
                            .a11y_static_text(notice.clone())
                            .px(px(14.))
                            .py(px(8.))
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(notice)
                    }))
                    .child(
                        div().max_h(px(400.)).w_full().overflow_hidden().child(
                            v_flex()
                                .id("global-search-scroll")
                                .max_h(px(400.))
                                .overflow_y_scrollbar()
                                .child(results),
                        ),
                    )
                    .child(
                        h_flex()
                            .h(px(32.))
                            .px(px(14.))
                            .bg(p.surface)
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap(px(8.))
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
                                            .child("jump to message"),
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
                                    .child("Full-text search"),
                            ),
                    )
                    .focus_trap("global-search-card", &self.dialog_overlay_focus),
            )
    }
}

/// Parses a search snippet into `(text, is_highlighted)` segments.
///
/// Splits on the [`SNIPPET_OPEN`] and [`SNIPPET_CLOSE`] markers that full-text search puts
/// around matches, never leaking them, and falls back to case-insensitive `query` matching
/// when there are none. Everything else, such as a literal `<mark>` tag, is message text.
#[must_use]
pub fn parse_highlighted_snippet(snippet: &str, query: &str) -> Vec<(String, bool)> {
    let cleaned = snippet.replace('\n', " ");

    if cleaned.contains(SNIPPET_OPEN) || cleaned.contains(SNIPPET_CLOSE) {
        let mut segments = Vec::new();
        let mut highlighted = false;
        for part in cleaned.split_inclusive([SNIPPET_OPEN, SNIPPET_CLOSE]) {
            let text = part.trim_end_matches([SNIPPET_OPEN, SNIPPET_CLOSE]);
            if !text.is_empty() {
                segments.push((text.to_owned(), highlighted));
            }
            highlighted = part.ends_with(SNIPPET_OPEN);
        }
        return segments;
    }

    let needle = query.trim();
    if needle.is_empty() {
        return vec![(cleaned, false)];
    }

    let lower_text = cleaned.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if lower_needle.is_empty()
        || !lower_text.contains(&lower_needle)
        || lower_text.len() != cleaned.len()
    {
        return vec![(cleaned, false)];
    }

    let mut segments = Vec::new();
    let mut cursor = 0usize;
    let needle_len = lower_needle.len();
    while let Some(rel_pos) = lower_text.get(cursor..).and_then(|s| s.find(&lower_needle)) {
        let start = cursor + rel_pos;
        let end = start + needle_len;
        let Some(matched) = cleaned.get(start..end) else {
            break;
        };
        if start > cursor
            && let Some(before) = cleaned.get(cursor..start)
        {
            segments.push((before.to_owned(), false));
        }
        segments.push((matched.to_owned(), true));
        cursor = end;
    }
    if let Some(tail) = cleaned.get(cursor..)
        && !tail.is_empty()
    {
        segments.push((tail.to_owned(), false));
    }
    segments
}

/// Renders a search hit snippet with styled Indigo-bordered highlight spans (never raw markers).
fn render_highlighted_snippet(segments: Vec<(String, bool)>, p: ShalePalette) -> impl IntoElement {
    let mut row = h_flex()
        .flex_wrap()
        .items_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(p.muted_foreground);

    for (idx, (seg, is_match)) in segments.into_iter().enumerate() {
        if is_match {
            row = row.child(
                div()
                    .id(("search-match", idx))
                    .test_support()
                    .px(px(3.))
                    .rounded(px(3.))
                    .bg(p.primary.opacity(0.20))
                    .border_1()
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.foreground)
                    .font_weight(FontWeight::SEMIBOLD)
                    // A quoted phrase or a long token can be wider than the row.
                    .max_w_full()
                    .child(seg),
            );
        } else {
            row = row.child(div().child(seg));
        }
    }
    row
}
