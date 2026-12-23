//! The index status of a knowledge folder row, shared by Settings and the Inspector.

use crate::views::a11y::AccessibleElementExt as _;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::{AppCommand, KnowledgeIndexState};

use crate::state::KnowledgeFolder;
use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

impl ShaleRootView {
    /// State of the index, when it was last updated and how large it is. `id_prefix`
    /// keeps the element ids of the two places apart.
    pub(crate) fn render_knowledge_index_status(
        &self,
        id_prefix: &str,
        idx: usize,
        folder: &KnowledgeFolder,
        p: &ShalePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // The progress of a run says more than the state "waiting" or "indexing".
        let shows_progress = self.state.knowledge_index_progress.contains_key(&folder.id);
        let badge = folder
            .index_badge()
            .filter(|_| !(shows_progress && folder.is_being_indexed()));
        let summary = folder.index_summary();
        let problem = folder.index_problem();
        if badge.is_none() && summary.is_none() {
            return None;
        }
        let badge_color = match folder.index_state {
            KnowledgeIndexState::Failed(_) => p.danger,
            KnowledgeIndexState::Never
            | KnowledgeIndexState::Stopped
            | KnowledgeIndexState::Unreachable => p.warning,
            KnowledgeIndexState::Queued
            | KnowledgeIndexState::Indexing
            | KnowledgeIndexState::Ready => p.primary,
        };
        let fid_as_is = folder.id.clone();
        Some(
            v_flex()
                .w_full()
                .min_w_0()
                .gap(px(2.))
                .text_size(px(11.))
                .text_color(p.tertiary)
                .child(
                    h_flex()
                        .gap(px(6.))
                        .flex_wrap()
                        .when_some(badge, |this, badge| {
                            this.child(
                                div()
                                    .id(SharedString::from(format!("{id_prefix}-state-{idx}")))
                                    .test_support()
                                    .a11y_static_text(badge)
                                    .text_color(badge_color)
                                    .child(badge),
                            )
                        })
                        .when_some(summary, |this, summary| this.child(summary)),
                )
                .when_some(problem, |this, problem| {
                    this.child(div().text_color(p.muted_foreground).child(problem))
                })
                .when(folder.can_index_as_is(), |this| {
                    this.child(
                        h_flex().child(
                            Button::new(SharedString::from(format!("{id_prefix}-as-is-{idx}")))
                                .outline()
                                .xsmall()
                                .label("Index as it is now")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.emit_command(AppCommand::IndexKnowledgeFolderAsIs {
                                        folder_id: fid_as_is.clone(),
                                    });
                                    cx.notify();
                                })),
                        ),
                    )
                })
                .into_any_element(),
        )
    }
}
