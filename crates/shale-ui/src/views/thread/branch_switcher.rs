//! Branch switcher pill (`< 2/3 >`), collapsible reasoning disclosure, and citation sources drawer.

use std::ops::Range;

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, StyledText, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, ConversationId, Message, MessageId};

use crate::state::{KnowledgeCitation, estimate_tokens, strip_markdown_plain, word_count};
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, tabular_mono_features};
use crate::views::{ShaleRootView, keyed_focus_handle};

use super::find_bar::build_in_chat_highlight_styles;

/// Extracted collapsible reasoning data for a single assistant message row.
pub(super) struct ReasoningRowData {
    pub(super) tok_hint: String,
    pub(super) open: bool,
    pub(super) text: String,
    pub(super) find_matches: Vec<(usize, Range<usize>)>,
    pub(super) active_find_ix: usize,
}

/// Inputs required to render the inline sibling branch switcher pill (`< 2/3 >`).
pub(super) struct BranchSwitcherProps {
    pub(super) conv_id: ConversationId,
    pub(super) msg_id: MessageId,
    pub(super) ix: usize,
    pub(super) sib_idx: usize,
    pub(super) sib_total: usize,
    pub(super) is_first_branched: bool,
    pub(super) p: ShalePalette,
    pub(super) mono: SharedString,
}

/// Renders the sibling branch switcher pill (`< 2/3 >`) for branched message rows.
pub(super) fn render_branch_switcher(
    view: &Entity<ShaleRootView>,
    props: BranchSwitcherProps,
) -> impl IntoElement {
    let BranchSwitcherProps {
        conv_id,
        msg_id,
        ix,
        sib_idx,
        sib_total,
        is_first_branched,
        p,
        mono,
    } = props;
    let view_prev = view.clone();
    let view_next = view.clone();
    let prev_id: gpui_kit::ElementId = if is_first_branched {
        "branch-prev".into()
    } else {
        ("branch-prev", ix).into()
    };
    let next_id: gpui_kit::ElementId = if is_first_branched {
        "branch-next".into()
    } else {
        ("branch-next", ix).into()
    };

    h_flex()
        .h(px(22.))
        .px(px(4.))
        .gap(px(2.))
        .rounded(px(5.))
        .bg(p.elevated)
        .border_1()
        .border_color(p.border_subtle)
        .items_center()
        .flex_shrink_0()
        .child(
            Button::new(prev_id)
                .ghost()
                .xsmall()
                .icon(IconName::ChevronLeft)
                .accessibility_label("Previous branch")
                .disabled(sib_idx == 0)
                .on_click(move |_, _, cx| {
                    view_prev.update(cx, |this, cx| {
                        this.switch_branch(conv_id, msg_id, -1, cx);
                    });
                }),
        )
        .child(
            div()
                .id(if is_first_branched {
                    gpui_kit::ElementId::from("branch-counter")
                } else {
                    ("branch-counter", ix).into()
                })
                .test_support()
                .aria_label(format!("{}/{}", sib_idx + 1, sib_total))
                .px(px(4.))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono)
                .font_features(tabular_mono_features())
                .text_color(p.foreground)
                .whitespace_nowrap()
                .child(format!("{}/{}", sib_idx + 1, sib_total)),
        )
        .child(
            Button::new(next_id)
                .ghost()
                .xsmall()
                .icon(IconName::ChevronRight)
                .accessibility_label("Next branch")
                .disabled(sib_idx + 1 >= sib_total)
                .on_click(move |_, _, cx| {
                    view_next.update(cx, |this, cx| {
                        this.switch_branch(conv_id, msg_id, 1, cx);
                    });
                }),
        )
}

/// Shared row identity and styling context for collapsible row disclosures.
pub(super) struct RowDisclosureCtx<'a> {
    pub(super) msg_id: MessageId,
    pub(super) ix: usize,
    pub(super) p: ShalePalette,
    pub(super) mono: &'a SharedString,
}

/// Renders the collapsible reasoning / thought-process disclosure for an assistant message.
pub(super) fn render_reasoning_block(
    view: &Entity<ShaleRootView>,
    ctx: &RowDisclosureCtx<'_>,
    info: ReasoningRowData,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    let RowDisclosureCtx {
        msg_id,
        ix,
        p,
        mono,
    } = *ctx;
    let view_toggle = view.clone();
    let reasoning_focus = keyed_focus_handle(("focus-reasoning-toggle", ix), window, cx);
    v_flex()
        .w_full()
        .gap(px(6.))
        .child(
            div()
                .id(("reasoning-toggle", ix))
                .test_support()
                .aria_label(info.tok_hint.clone())
                .track_focus(&reasoning_focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .rounded(px(4.))
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .flex()
                .items_center()
                .gap(px(5.))
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .text_color(p.muted_foreground)
                .hover(|s| s.text_color(p.foreground))
                .shale_focus_ring(p)
                .on_click(move |_, _, cx| {
                    view_toggle.update(cx, |this, cx| {
                        if !this.state.expanded_reasoning.remove(&msg_id) {
                            this.state.expanded_reasoning.insert(msg_id);
                        }
                        this.scroller.update(cx, |s, cx| {
                            s.remeasure_items(ix..ix + 1, cx);
                        });
                        cx.notify();
                    });
                })
                .child(
                    Icon::new(if info.open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall(),
                )
                .child(info.tok_hint),
        )
        .when(info.open, |this| {
            let reasoning_body = if info.find_matches.is_empty() {
                div().child(info.text).into_any_element()
            } else {
                let highlights = build_in_chat_highlight_styles(
                    &info.find_matches,
                    info.active_find_ix,
                    &info.text,
                    p,
                );
                div()
                    .id(SharedString::from(format!(
                        "msg-reasoning-find-highlights-{ix}"
                    )))
                    .test_support()
                    .aria_label(format!(
                        "{} reasoning matches highlighted",
                        info.find_matches.len()
                    ))
                    .child(StyledText::new(info.text).with_highlights(highlights))
                    .into_any_element()
            };
            this.child(
                div()
                    .pl(px(12.))
                    .border_l_2()
                    .border_color(p.border)
                    .text_size(px(12.5))
                    .line_height(px(19.))
                    .text_color(p.muted_foreground)
                    .child(reasoning_body),
            )
        })
}

/// Renders clickable `[1]` citation pills and the collapsible `Sources (N)` drawer.
pub(super) fn render_sources_block(
    view: &Entity<ShaleRootView>,
    ctx: &RowDisclosureCtx<'_>,
    citations: Vec<KnowledgeCitation>,
    sources_open: bool,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    let RowDisclosureCtx {
        msg_id,
        ix,
        p,
        mono,
    } = *ctx;
    let count = citations.len();
    let view_toggle = view.clone();
    let sources_focus = keyed_focus_handle(("focus-sources-toggle", ix), window, cx);
    let mut pill_row = h_flex().gap(px(6.)).items_center().flex_wrap();
    pill_row = pill_row.child(
        div()
            .id(if ix == 1 {
                gpui_kit::ElementId::from("sources-drawer-toggle")
            } else {
                ("sources-drawer-toggle", ix).into()
            })
            .test_support()
            .aria_label(format!("Sources ({count})"))
            .track_focus(&sources_focus)
            .tab_index(0)
            .tab_stop(true)
            .cursor_pointer()
            .h(px(22.))
            .px(px(8.))
            .rounded(px(5.))
            .bg(if sources_open {
                p.primary.opacity(0.14)
            } else {
                p.elevated
            })
            .border_1()
            .border_color(if sources_open {
                p.primary.opacity(0.45)
            } else {
                p.border_subtle
            })
            .hover(|s| s.bg(p.sidebar_hover))
            .shale_focus_ring(p)
            .flex()
            .items_center()
            .gap(px(5.))
            .whitespace_nowrap()
            .flex_shrink_0()
            .on_click(move |_, _, cx| {
                view_toggle.update(cx, |this, cx| {
                    if !this.state.expanded_sources.remove(&msg_id) {
                        this.state.expanded_sources.insert(msg_id);
                    }
                    this.scroller.update(cx, |s, cx| {
                        s.remeasure_items(ix..ix + 1, cx);
                    });
                    cx.notify();
                });
            })
            .child(
                Icon::new(if sources_open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .xsmall()
                .text_color(if sources_open {
                    p.primary
                } else {
                    p.muted_foreground
                }),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .font_family(mono.clone())
                    .font_features(tabular_mono_features())
                    .text_color(if sources_open {
                        p.primary
                    } else {
                        p.foreground
                    })
                    .whitespace_nowrap()
                    .child(format!("Sources ({count})")),
            ),
    );

    for cite in &citations {
        let cite_idx = cite.index;
        let view_pill = view.clone();
        let cite_focus =
            keyed_focus_handle(("focus-citation-pill", ix * 32 + cite_idx), window, cx);
        pill_row = pill_row.child(
            div()
                .id(if ix == 1 && cite_idx == 1 {
                    gpui_kit::ElementId::from("citation-pill-1")
                } else {
                    ("citation-pill", ix * 32 + cite_idx).into()
                })
                .test_support()
                .aria_label(format!("Citation [{cite_idx}] {}", cite.path))
                .track_focus(&cite_focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .h(px(20.))
                .px(px(6.))
                .rounded(px(4.))
                .bg(p.primary.opacity(0.14))
                .border_1()
                .border_color(p.primary.opacity(0.35))
                .hover(|s| s.bg(p.primary.opacity(0.22)))
                .shale_focus_ring(p)
                .flex()
                .items_center()
                .gap(px(4.))
                .whitespace_nowrap()
                .flex_shrink_0()
                .on_click(move |_, _, cx| {
                    view_pill.update(cx, |this, cx| {
                        this.state.expanded_sources.insert(msg_id);
                        this.scroller.update(cx, |s, cx| {
                            s.remeasure_items(ix..ix + 1, cx);
                        });
                        cx.notify();
                    });
                })
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.primary)
                        .child(format!("[{cite_idx}]")),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .text_color(p.muted_foreground)
                        .max_w(px(180.))
                        .truncate()
                        .child(format!("{}:{}", cite.path, cite.line)),
                ),
        );
    }

    let mut drawer = v_flex().w_full().gap(px(6.)).child(pill_row);
    if sources_open {
        let mut list = v_flex()
            .id(if ix == 1 {
                gpui_kit::ElementId::from("sources-drawer-panel")
            } else {
                ("sources-drawer-panel", ix).into()
            })
            .test_support()
            .aria_label("Cited sources")
            .w_full()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .overflow_hidden();
        for (c_ix, cite) in citations.iter().enumerate() {
            list = list.child(
                v_flex()
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(3.))
                    .when(c_ix > 0, |this| {
                        this.border_t_1().border_color(p.border_subtle)
                    })
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(p.primary.opacity(0.16))
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.primary)
                                    .whitespace_nowrap()
                                    .child(format!("[{}]", cite.index)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .truncate()
                                    .child(format!("{}:{}", cite.path, cite.line)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(17.))
                            .text_color(p.muted_foreground)
                            .child(cite.excerpt.clone()),
                    ),
            );
        }
        drawer = drawer.child(list);
    }
    drawer
}

/// Inputs required to render the hover-revealed message action buttons and word/token badge.
pub(super) struct SecondaryActionsProps<'a> {
    pub(super) conv_id: ConversationId,
    pub(super) msg_id: MessageId,
    pub(super) msg: &'a Message,
    pub(super) ix: usize,
    pub(super) is_user: bool,
    pub(super) is_assistant: bool,
    pub(super) is_cancelled: bool,
    pub(super) copied: bool,
    pub(super) copied_plain: bool,
    pub(super) always_show_secondary: bool,
    pub(super) row_group: SharedString,
    pub(super) p: ShalePalette,
    pub(super) mono: &'a SharedString,
}

/// Renders the hover-revealed secondary actions strip (Copy, Copy plain, Regenerate, Fork, Continue,
/// and the assistant word/token badge).
pub(super) fn render_secondary_actions_strip(
    view: &Entity<ShaleRootView>,
    props: SecondaryActionsProps<'_>,
) -> impl IntoElement {
    let SecondaryActionsProps {
        conv_id,
        msg_id,
        msg,
        ix,
        is_user,
        is_assistant,
        is_cancelled,
        copied,
        copied_plain,
        always_show_secondary,
        row_group,
        p,
        mono,
    } = props;
    let mut secondary_left = h_flex().items_center().gap(px(4.)).flex_wrap();

    if !is_user {
        let view_copy = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-copy", ix))
                .ghost()
                .xsmall()
                .icon(if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                })
                .label(if copied { "Copied" } else { "Copy" })
                .tooltip("Copy Markdown")
                .on_click(move |_, _, cx| {
                    view_copy.update(cx, |this, cx| {
                        if let Some(text) = this
                            .state
                            .active_tree
                            .as_ref()
                            .and_then(|t| t.get(msg_id))
                            .map(|m| m.content.clone())
                        {
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                            this.state.copied_message_id = Some(msg_id);
                            this.state.copied_plain_message_id = None;
                            cx.notify();
                        }
                    });
                }),
        );
    }

    if is_assistant {
        let view_copy_plain = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-copy-plain", ix))
                .ghost()
                .xsmall()
                .label(if copied_plain {
                    "Copied plain"
                } else {
                    "Copy plain"
                })
                .tooltip("Copy plain text without Markdown formatting")
                .on_click(move |_, _, cx| {
                    view_copy_plain.update(cx, |this, cx| {
                        if let Some(plain_text) = this
                            .state
                            .active_tree
                            .as_ref()
                            .and_then(|t| t.get(msg_id))
                            .map(|m| strip_markdown_plain(&m.content))
                        {
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(plain_text));
                            this.state.copied_plain_message_id = Some(msg_id);
                            this.state.copied_message_id = None;
                            cx.notify();
                        }
                    });
                }),
        );

        let view_regen = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-regen", ix))
                .ghost()
                .xsmall()
                .icon(IconName::RefreshCw)
                .tooltip("Regenerate response")
                .on_click(move |_, _, cx| {
                    view_regen.update(cx, |this, _cx| {
                        let use_knowledge = this.state.knowledge_rag_enabled
                            && this.state.knowledge_folders.iter().any(|f| f.enabled);
                        this.emit_command(AppCommand::Regenerate {
                            conversation_id: conv_id,
                            assistant_message_id: msg_id,
                            provider_id: this.state.active_provider_id,
                            provider: this.state.active_provider,
                            model_id: this.state.active_model_id.clone(),
                            params: this.state.model_params.clone(),
                            use_knowledge,
                        });
                    });
                }),
        );

        let view_fork = view.clone();
        secondary_left = secondary_left.child(
            Button::new(("msg-fork", ix))
                .ghost()
                .xsmall()
                .icon(IconName::ExternalLink)
                .label("Fork")
                .tooltip("Fork new conversation from here")
                .on_click(move |_, _, cx| {
                    view_fork.update(cx, |this, _cx| {
                        this.emit_command(AppCommand::ForkConversation {
                            conversation_id: conv_id,
                            pivot_message_id: msg_id,
                            new_title: None,
                        });
                    });
                }),
        );

        if is_cancelled {
            let view_continue = view.clone();
            secondary_left = secondary_left.child(
                Button::new(SharedString::from(format!("msg-continue-{ix}")))
                    .ghost()
                    .xsmall()
                    .label("Continue")
                    .tooltip("Continue generating from where it stopped")
                    .on_click(move |_, _, cx| {
                        view_continue.update(cx, |this, _cx| {
                            let use_knowledge = this.state.knowledge_rag_enabled
                                && this.state.knowledge_folders.iter().any(|f| f.enabled);
                            this.emit_command(AppCommand::SendMessage {
                                conversation_id: conv_id,
                                parent_id: Some(msg_id),
                                content: "Continue".into(),
                                attachments: Vec::new(),
                                provider_id: this.state.active_provider_id,
                                provider: this.state.active_provider,
                                model_id: this.state.active_model_id.clone(),
                                params: this.state.model_params.clone(),
                                use_knowledge,
                            });
                        });
                    }),
            );
        }
    }

    let word_tok_badge = (is_assistant && !msg.content.trim().is_empty()).then(|| {
        let words = word_count(&msg.content);
        let toks = msg
            .usage
            .map(|u| u.output_tokens as usize)
            .unwrap_or_else(|| estimate_tokens(&msg.content));
        div()
            .px(px(6.))
            .py(px(2.))
            .rounded(px(4.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border_subtle)
            .text_size(px(11.))
            .font_weight(FontWeight::MEDIUM)
            .font_family(mono.clone())
            .font_features(tabular_mono_features())
            .text_color(p.tertiary)
            .whitespace_nowrap()
            .flex_shrink_0()
            .child(format!("{words} words · {toks} tok"))
    });

    h_flex()
        .id(SharedString::from(format!("msg-actions-hover-{ix}")))
        .flex_1()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .flex_wrap()
        .opacity(if always_show_secondary { 1.0 } else { 0.0 })
        .group_hover(row_group, |s| s.opacity(1.0))
        .child(secondary_left)
        .when_some(word_tok_badge, |this, badge| this.child(badge))
}
