//! Virtualized flat chat thread using `MessageScroller`, streaming Markdown, sparkline, citations, and MCP cards.

mod code_highlight;
mod find_bar;
#[cfg(test)]
mod in_chat_find_highlight_tests;
mod markdown;
mod message_row;
mod tool_arguments;
mod tool_cards;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    ClipboardItem, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StyleRefinement, Styled as _, Window, canvas, div, prelude::*, px,
};
use shale_core::{MessageId, StopReason};

use crate::motion::{INSPECTOR_EXPANDED_WIDTH, SIDEBAR_COLLAPSED_WIDTH, SIDEBAR_EXPANDED_WIDTH};
use crate::plain_text::try_strip_markdown_plain;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, UiFontScale};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

pub(crate) use code_highlight::shared_code_block_highlighter;
#[cfg(test)]
pub(crate) use find_bar::find_view_markdown;
pub use markdown::{
    build_blockquote_style, build_markdown_style, build_markdown_style_with_typography,
    code_block_copy_actions,
};
pub(crate) use markdown::{
    cached_base_markdown_style, code_block_actions_with_pane, format_tokens_per_sec,
};
use message_row::render_message_row;
pub(super) use tool_arguments::{render_syntax_json_box, render_tool_hints};

/// Longest reply that "Copy plain" converts on the UI thread. `gpui-kit` uses the same limit
/// for the Markdown that it parses there.
const MAX_IMMEDIATE_PLAIN_COPY_BYTES: usize = 4 * 1024;

/// Warning banner naming why the provider ended a reply early.
pub(crate) fn render_ended_early_notice(
    id: SharedString,
    reason: &StopReason,
    p: ShalePalette,
    ui: UiFontScale,
) -> impl IntoElement + use<> {
    let notice = SharedString::from(reason.notice().into_owned());
    h_flex()
        .id(id)
        .test_support()
        .a11y_static_text(notice.clone())
        .w_full()
        .px(px(12.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(p.warning.opacity(0.10))
        .border_1()
        .border_color(p.warning.opacity(0.35))
        .gap(px(8.))
        .items_center()
        .child(
            Icon::new(IconName::TriangleAlert)
                .small()
                .text_color(p.warning),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(ui.px(12.5))
                .text_color(p.foreground)
                .child(notice),
        )
}

/// Estimates the inner width available to full-width Mermaid cards inside
/// the active chat thread column, accounting for the sidebar, inspector, artifact pane,
/// row horizontal padding (`px_4`), the `760px` thread column cap, and the card border.
#[must_use]
pub(crate) fn estimate_thread_card_inner_width(
    viewport_w: f32,
    sidebar_collapsed: bool,
    inspector_visible: bool,
    artifact_pane_width: f32,
) -> f32 {
    let sidebar_w = if sidebar_collapsed {
        SIDEBAR_COLLAPSED_WIDTH
    } else {
        SIDEBAR_EXPANDED_WIDTH
    };
    let inspector_w = if inspector_visible {
        INSPECTOR_EXPANDED_WIDTH
    } else {
        0.0
    };
    let thread_pane_w = (viewport_w - sidebar_w - inspector_w - artifact_pane_width).max(200.0);
    let row_inner_w = (thread_pane_w - 32.0).min(760.0);
    (row_inner_w - 2.0).max(180.0)
}

impl ShaleRootView {
    /// Copies a reply without its Markdown syntax. A long reply is converted in the background,
    /// and reaches the clipboard when that is done.
    fn copy_message_plain(&mut self, msg_id: MessageId, cx: &mut Context<Self>) {
        let Some(message) = self.state.active_tree.as_ref().and_then(|t| t.get(msg_id)) else {
            return;
        };
        let content = message.content.clone();
        if content.len() <= MAX_IMMEDIATE_PLAIN_COPY_BYTES {
            let plain = try_strip_markdown_plain(&content);
            self.finish_plain_copy(msg_id, &content, plain, cx);
            return;
        }
        let converted = cx.background_spawn(async move {
            let plain = try_strip_markdown_plain(&content);
            (content, plain)
        });
        self.plain_copy_task = Some(cx.spawn(async move |this, cx| {
            let (content, plain) = converted.await;
            // The window may have closed in the meantime.
            let _ = this.update(cx, |this, cx| {
                this.finish_plain_copy(msg_id, &content, plain, cx);
            });
        }));
    }

    /// Puts the converted reply on the clipboard, or its Markdown if `plain` is `None`.
    fn finish_plain_copy(
        &mut self,
        msg_id: MessageId,
        content: &str,
        plain: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.plain_copy_task = None;
        self.state.set_plain_copy_result(msg_id, plain.is_some());
        self.state.announce("Copied plain");
        let text = plain.unwrap_or_else(|| content.trim().to_owned());
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        cx.notify();
    }

    pub(crate) fn copy_message_markdown(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        if let Some(message) = self
            .state
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
        {
            cx.write_to_clipboard(ClipboardItem::new_string(message.content.clone()));
            self.state.copied_message_id = Some(message_id);
            self.state.copied_plain_message_id = None;
            self.plain_copy_task = None;
            self.state.announce("Copied");
            cx.notify();
        }
    }

    /// Measures every message again after the zoom changed, and keeps the reader at the same
    /// place inside the message at the top of the view.
    ///
    /// Runs before the list is laid out and compares against the applied zoom, so it covers every
    /// way the zoom can change, including a change made in another window.
    pub(crate) fn sync_message_list_zoom(&mut self, cx: &mut Context<Self>) {
        let ui = UiFontScale::from_app(cx);
        if self.measured_message_zoom != ui {
            self.measured_message_zoom = ui;
            self.scroller.update(cx, |s, cx| s.remeasure(cx));
        }
    }

    pub(crate) fn render_thread(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.state.active_message_count() == 0 {
            return self.render_empty_state(window, cx).into_any_element();
        }

        let p = ShalePalette::from_app(cx);
        let view = cx.entity();
        let row_style = StyleRefinement::default().px(px(0.)).pb(px(0.));
        // `list_example` uses a short list inset; rows carry their own padding.
        let list_style = StyleRefinement::default().pt(px(4.)).pb(px(4.));

        let scroller = MessageScroller::new(
            "shale-message-scroller",
            self.scroller.clone(),
            move |ix, window, cx| render_message_row(&view, ix, window, cx),
        )
        .scrollbar(true)
        .jump_button(true)
        .with_jump_button_label("Jump to latest")
        .with_bottom_fade(p.background)
        .with_row_style(row_style)
        .with_list_style(list_style);

        let (composer, floating) = self.render_composer(window, cx);
        v_flex()
            .on_children_prepainted(self.fit_composer_to_column())
            .id("shale-thread-pane")
            .role(AccessRole::Region)
            .test_support()
            .aria_label("Chat messages")
            .track_focus(&self.thread_focus)
            .shale_focus_ring_shadow_only(p)
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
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
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // A question must not hide the chat it is about.
                    .when(self.has_elicitation_card(), |this| this.min_h(px(48.)))
                    .w_full()
                    .overflow_hidden()
                    .child(scroller)
                    .when_some(self.latency_probe.as_ref(), |this, probe| {
                        let probe = probe.clone_handle();
                        this.child(
                            div().absolute().inset_0().child(
                                canvas(
                                    move |bounds, _, _| {
                                        probe.record_thread_viewport_bounds(bounds);
                                    },
                                    |_, _, _, _| {},
                                )
                                .size_full(),
                            ),
                        )
                    })
                    .when(self.state.in_chat_find_open, |this| {
                        this.child(self.render_in_chat_find_bar(window, cx))
                    })
                    .children(floating),
            )
            .children(self.render_elicitation_card(cx))
            .child(composer)
            .into_any_element()
    }
}
