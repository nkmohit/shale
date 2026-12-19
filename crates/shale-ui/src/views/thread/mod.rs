//! Virtualized flat chat thread using `MessageScroller`, streaming Markdown, sparkline,
//! citations, branch switchers, In-Chat Find, and inline MCP tool approval cards.

mod branch_switcher;
mod find_bar;
mod markdown;
mod message_row;
mod tool_cards;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::v_flex;
use gpui_kit::{
    Context, IntoElement, ParentElement as _, StyleRefinement, Styled as _, Window, div,
    prelude::*, px,
};

use crate::theme::{ShaleFocusRingExt as _, ShalePalette};
use crate::views::ShaleRootView;

pub(crate) use markdown::code_block_actions_with_pane;
pub use markdown::{
    build_blockquote_style, build_markdown_style, build_markdown_style_with_typography,
    code_block_copy_actions,
};

use message_row::render_message_row;

impl ShaleRootView {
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

        v_flex()
            .id("shale-thread-pane")
            .test_support()
            .aria_label("Chat thread")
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
                    .w_full()
                    .overflow_hidden()
                    .child(scroller)
                    .when(self.state.in_chat_find_open, |this| {
                        this.child(self.render_in_chat_find_bar(window, cx))
                    }),
            )
            .child(self.render_composer(window, cx))
            .into_any_element()
    }
}
