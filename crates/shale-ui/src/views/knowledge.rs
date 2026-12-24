//! Parts of a knowledge folder row that Settings and the Inspector share: its index
//! status, and the confirmation before its index is deleted.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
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
        let badge = folder.index_badge();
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
                                    .aria_label(badge)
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

    /// Question shown under a folder row after its Remove button was clicked.
    pub(crate) fn render_knowledge_remove_confirm(
        &self,
        id_prefix: &str,
        idx: usize,
        folder: &KnowledgeFolder,
        p: &ShalePalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.state.confirm_remove_knowledge_folder.as_deref() != Some(&folder.id) {
            return None;
        }
        let question = folder.remove_question();
        let fid_remove = folder.id.clone();
        let fid_disable = folder.id.clone();
        Some(
            v_flex()
                .id(SharedString::from(format!(
                    "{id_prefix}-remove-banner-{idx}"
                )))
                .test_support()
                .aria_label(question.clone())
                .w_full()
                .px(px(12.))
                .py(px(8.))
                .gap(px(6.))
                .bg(p.danger.opacity(0.10))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.foreground)
                        .child(question),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .flex_wrap()
                        .child(
                            Button::new(SharedString::from(format!(
                                "{id_prefix}-remove-confirm-{idx}"
                            )))
                            .danger()
                            .xsmall()
                            .label("Remove")
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.state.confirm_remove_knowledge_folder = None;
                                    this.state.knowledge_folders.retain(|f| f.id != fid_remove);
                                    this.emit_command(AppCommand::RemoveKnowledgeFolder {
                                        folder_id: fid_remove.clone(),
                                    });
                                    cx.notify();
                                },
                            )),
                        )
                        .when(folder.enabled, |this| {
                            this.child(
                                Button::new(SharedString::from(format!(
                                    "{id_prefix}-remove-disable-{idx}"
                                )))
                                .outline()
                                .xsmall()
                                .label("Turn off instead")
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.state.confirm_remove_knowledge_folder = None;
                                        if let Some(folder) = this
                                            .state
                                            .knowledge_folders
                                            .iter_mut()
                                            .find(|f| f.id == fid_disable)
                                        {
                                            folder.enabled = false;
                                        }
                                        this.emit_command(AppCommand::ToggleKnowledgeFolder {
                                            folder_id: fid_disable.clone(),
                                            enabled: false,
                                        });
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!(
                                "{id_prefix}-remove-cancel-{idx}"
                            )))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.state.confirm_remove_knowledge_folder = None;
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .into_any_element(),
        )
    }
}
