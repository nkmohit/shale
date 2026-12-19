//! Global Full-Text Search (`Cmd/Ctrl-Shift-F`) modal renderer and snippet highlighter.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::Input;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, Role, SearchHit};

use crate::state::{AppMode, relative_time_short, search_hit_has_code};
use crate::theme::{ShalePalette, kbd_chip, popover_shadow, tabular_mono_features};
use crate::views::ShaleRootView;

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
        let hits = self.state.filtered_search_hits();
        if hits.is_empty() {
            return;
        }
        let idx = self.state.global_search_selected.min(hits.len() - 1);
        if let Some(hit) = hits.get(idx).cloned() {
            self.jump_to_search_hit(&hit, window, cx);
        }
    }

    pub(crate) fn jump_to_search_hit(
        &mut self,
        hit: &SearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conv_id = hit.conversation_id;
        let msg_id = hit.message_id;
        self.state.global_search_open = false;
        self.state.mode = AppMode::Chat;
        self.active_prompt_vars = None;
        self.state.highlighted_message_id = Some(msg_id);
        self.state.pending_scroll_message_id = Some(msg_id);
        self.state.pending_conversation_id = Some(conv_id);
        self.emit_command(AppCommand::SelectConversation {
            conversation_id: conv_id,
        });
        if self
            .state
            .active_tree
            .as_ref()
            .is_some_and(|tree| tree.conversation().id == conv_id)
            && let Some(row_ix) = self.state.active_row_index(msg_id)
        {
            self.state.pending_scroll_message_id = None;
            self.scroller.update(cx, |s, cx| {
                s.scroll_to_item(row_ix, cx);
            });
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn render_global_search(
        &self,
        _window: &mut Window,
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

        let all_active = role_filter.is_none() && !has_code_only;
        let all_pill = div()
            .id("search-filter-all")
            .test_support()
            .aria_label("Filter All")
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
                    .text_color(p.primary)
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
                this.state.global_search_role_filter = None;
                this.state.global_search_has_code_only = false;
                this.state.global_search_selected = 0;
                cx.notify();
            }))
            .child("All");

        let role_pill =
            |id: &'static str, label: &'static str, target: Role, cx: &mut Context<Self>| {
                let active = role_filter == Some(target);
                div()
                    .id(id)
                    .test_support()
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
                            .text_color(p.primary)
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
                        cx.notify();
                    }))
                    .child(label)
            };

        let code_pill = h_flex()
            .id("search-filter-has-code")
            .test_support()
            .aria_label("Filter Has Code")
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
                    .text_color(p.primary)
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

        let mut results = v_flex().w_full().p(px(8.)).gap(px(6.));
        if hits.is_empty() {
            results = results.child(
                div()
                    .py(px(32.))
                    .w_full()
                    .text_center()
                    .text_size(px(13.))
                    .text_color(p.muted_foreground)
                    .child("No matching messages found."),
            );
        } else {
            for (idx, hit) in hits.iter().enumerate() {
                let is_selected = idx == selected_hit;
                let hit_clone = hit.clone();
                let rel = relative_time_short(hit.created_at);
                let has_code = search_hit_has_code(hit, self.state.active_tree.as_ref());
                let role_label = match hit.role {
                    Role::User => "User",
                    Role::Assistant => "Assistant",
                    Role::System => "System",
                    Role::Tool => "Tool",
                };
                results = results.child(
                    v_flex()
                        .id(SharedString::from(format!("search-hit-{idx}")))
                        .test_support()
                        .aria_label(hit.conversation_title.clone())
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
                            this.jump_to_search_hit(&hit_clone, window, cx);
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
                                                .child(hit.conversation_title.clone()),
                                        )
                                        .child(
                                            Tag::custom(p.elevated, p.muted_foreground, p.border)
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
                                        .when(has_code, |this| {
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
                        .child(render_highlighted_snippet(&hit.snippet, &search_query, p)),
                );
            }
        }

        let hits_count_label = format!("{} hits · {elapsed_ms}ms", hits.len());

        div()
            .id("shale-global-search")
            .test_support()
            .aria_label("Global search")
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
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }),
            )
            .child(
                v_flex()
                    .id("global-search-card")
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
                                    Input::new(&self.global_search_input)
                                        .id("global-search-input")
                                        .appearance(false)
                                        .aria_label("Search all conversations"),
                                ),
                            )
                            .child(
                                div()
                                    .id("global-search-count")
                                    .test_support()
                                    .aria_label(hits_count_label.clone())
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
                            .child(role_pill("search-filter-user", "User", Role::User, cx))
                            .child(role_pill(
                                "search-filter-assistant",
                                "Assistant",
                                Role::Assistant,
                                cx,
                            ))
                            .child(code_pill),
                    )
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
                    ),
            )
    }
}

///
/// Handles `<mark>...</mark>` tags emitted by full-text search without ever leaking raw tags,
/// and falls back to case-insensitive `query` matching when no `<mark>` markers are present.
#[must_use]
pub fn parse_highlighted_snippet(snippet: &str, query: &str) -> Vec<(String, bool)> {
    let cleaned = snippet.replace('\n', " ");

    if cleaned.contains("<mark>") || cleaned.contains("</mark>") {
        let mut segments = Vec::new();
        let mut rest = cleaned.as_str();
        while let Some(open_idx) = rest.find("<mark>") {
            let before = &rest[..open_idx];
            if !before.is_empty() {
                let stripped = before.replace("</mark>", "");
                if !stripped.is_empty() {
                    segments.push((stripped, false));
                }
            }
            let after_open = &rest[open_idx + "<mark>".len()..];
            if let Some(close_idx) = after_open.find("</mark>") {
                let marked = &after_open[..close_idx];
                if !marked.is_empty() {
                    segments.push((marked.to_owned(), true));
                }
                rest = &after_open[close_idx + "</mark>".len()..];
            } else {
                let tail = after_open.replace("<mark>", "");
                if !tail.is_empty() {
                    segments.push((tail, true));
                }
                rest = "";
                break;
            }
        }
        if !rest.is_empty() {
            let stripped = rest.replace("</mark>", "").replace("<mark>", "");
            if !stripped.is_empty() {
                segments.push((stripped, false));
            }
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

/// Renders a search hit snippet with styled Indigo-bordered highlight spans (never raw `<mark>` tags).
fn render_highlighted_snippet(snippet: &str, query: &str, p: ShalePalette) -> impl IntoElement {
    let segments = parse_highlighted_snippet(snippet, query);

    let mut row = h_flex()
        .flex_wrap()
        .items_center()
        .text_size(px(12.))
        .line_height(px(18.))
        .text_color(p.muted_foreground);

    for (seg, is_match) in segments {
        if is_match {
            row = row.child(
                div()
                    .px(px(3.))
                    .rounded(px(3.))
                    .bg(p.primary.opacity(0.20))
                    .border_1()
                    .border_color(p.primary.opacity(0.45))
                    .text_color(p.foreground)
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_nowrap()
                    .child(seg),
            );
        } else {
            row = row.child(div().child(seg));
        }
    }
    row
}
