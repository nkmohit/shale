//! Header, version menu and toolbar of the artifact pane.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ClickEvent, Context, FocusHandle, FontWeight, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window, div, prelude::*, px,
};
use shale_core::{ArtifactHistory, ArtifactKind, ArtifactRevision};

use crate::state::ArtifactViewMode;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, count_label};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

/// What the version menu of the artifact pane shows.
pub(super) struct ArtifactDropdownProps<'a> {
    pub(super) branch_artifacts: &'a [ArtifactHistory],
    pub(super) active_id: Option<&'a str>,
    pub(super) selector_focus: &'a FocusHandle,
    pub(super) p: ShalePalette,
    pub(super) mono: SharedString,
}

/// What the toolbar of the artifact pane shows.
pub(super) struct ArtifactToolbarProps<'a> {
    pub(super) rev: &'a ArtifactRevision,
    pub(super) clamped_idx: usize,
    pub(super) view_mode: ArtifactViewMode,
    pub(super) can_diff: bool,
    pub(super) hunk_count: usize,
    pub(super) active_hunk_idx: usize,
    pub(super) selected_range: Option<(usize, usize)>,
    pub(super) p: ShalePalette,
    pub(super) mono: SharedString,
}

impl ShaleRootView {
    pub(super) fn render_artifact_header(
        &self,
        active: Option<&(ArtifactHistory, ArtifactRevision)>,
        branch_count: usize,
        selector_focus: &FocusHandle,
        p: ShalePalette,
        mono: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (title, meta, version_count, current_version) = match active {
            Some((history, rev)) => {
                let bytes = format_byte_size(rev.byte_len);
                let live = self.artifact_progress(rev).label_suffix();
                let meta = format!(
                    "{} · {}{}",
                    count_label(rev.line_count as u64, "line", "lines"),
                    bytes,
                    live
                );
                (
                    rev.title.clone(),
                    meta,
                    history.version_count(),
                    rev.version,
                )
            }
            None => ("Artifact Pane".to_owned(), "0 artifacts".to_owned(), 0, 0),
        };

        let mut header = h_flex()
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(8.))
            .gap(px(6.))
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(p.border);

        // Left: dropdown selector + version switcher
        let mut left = h_flex().flex_1().min_w_0().gap(px(6.)).items_center();

        left = left.child(
            div()
                .id("artifact-pane-selector")
                .role(AccessRole::Button)
                .aria_expanded(self.state.artifact_pane.dropdown_open)
                .test_support()
                .aria_label(format!("Choose artifact, current: {title}"))
                .track_focus(selector_focus)
                .tab_index(0)
                .tab_stop(true)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .bg(p.elevated)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .max_w(px(210.))
                .overflow_hidden()
                .hover(|s| s.border_color(p.primary.opacity(0.6)))
                .shale_focus_ring(p)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.dropdown_open =
                        !this.state.artifact_pane.dropdown_open;
                    cx.notify();
                }))
                .child(Icon::new(IconName::FileText).xsmall().text_color(p.primary))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.foreground)
                        .truncate()
                        .child(title),
                )
                .when(branch_count > 1, |el| {
                    el.child(
                        Icon::new(IconName::ChevronDown)
                            .xsmall()
                            .text_color(p.muted_foreground),
                    )
                }),
        );

        if version_count > 1 {
            left = left.child(
                h_flex()
                    .id("artifact-pane-version-pill")
                    .role(AccessRole::Group)
                    .aria_label(format!("Version {current_version} of {version_count}"))
                    .test_support()
                    .gap(px(2.))
                    .items_center()
                    .px(px(4.))
                    .py(px(2.))
                    .rounded(px(6.))
                    .bg(p.muted)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        Button::new("artifact-version-prev")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::ChevronLeft)
                            .tooltip("Previous version")
                            .disabled(current_version <= 1)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_artifact_version(-1);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .px(px(4.))
                            .text_size(px(11.))
                            .font_family(mono.clone())
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child(format!("v{current_version} of {version_count}")),
                    )
                    .child(
                        Button::new("artifact-version-next")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::ChevronRight)
                            .tooltip("Next version")
                            .disabled(current_version >= version_count)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_artifact_version(1);
                                cx.notify();
                            })),
                    ),
            );
        }

        // Right: line/byte count + close button
        let right = h_flex()
            .gap(px(6.))
            .items_center()
            .flex_shrink_0()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_family(mono)
                    .text_color(p.muted_foreground)
                    .whitespace_nowrap()
                    .child(meta),
            )
            .child(
                Button::new("artifact-pane-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close artifact pane (Esc)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_artifact_pane(cx);
                    })),
            );

        header = header.child(left).child(right);
        header
    }

    pub(super) fn render_artifact_dropdown(
        &self,
        props: ArtifactDropdownProps<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ArtifactDropdownProps {
            branch_artifacts,
            active_id,
            selector_focus,
            p,
            mono,
        } = props;

        let mut list = v_flex()
            .id("artifact-pane-dropdown")
            .role(AccessRole::ListBox)
            .aria_label("Artifacts")
            .test_support()
            .w_full()
            .max_h(px(200.))
            .overflow_y_scrollbar()
            .bg(p.popover)
            .border_b_1()
            .border_color(p.border)
            .p(px(6.))
            .gap(px(2.));

        if branch_artifacts.is_empty() {
            list = list.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(11.5))
                    .text_color(p.muted_foreground)
                    .child("No branch artifacts extracted"),
            );
        } else {
            for (idx, history) in branch_artifacts.iter().enumerate() {
                let is_selected = active_id == Some(history.id.as_str());
                let target_id = history.id.clone();
                let row_focus = keyed_focus_handle(("focus-artifact-dropdown", idx), window, cx);
                let selector_focus = selector_focus.clone();
                let versions = history.version_count();
                let lang = history
                    .language
                    .as_deref()
                    .unwrap_or(kind_badge_label(history.kind))
                    .to_owned();

                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("artifact-dropdown-item-{idx}")))
                        .role(AccessRole::ListBoxOption)
                        .aria_label(history.title.clone())
                        .aria_selected(is_selected)
                        .test_support()
                        .track_focus(&row_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .w_full()
                        .px(px(7.))
                        .py(px(4.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(gpui_kit::transparent_black())
                        .shale_focus_ring(p)
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .cursor_pointer()
                        .bg(if is_selected {
                            p.selection
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| s.bg(p.sidebar_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_artifact_by_id(target_id.clone(), None, None, window, cx);
                            // Choosing a row closes the dropdown, so return to its selector.
                            selector_focus.focus(window, cx);
                        }))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(if is_selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(p.foreground)
                                .truncate()
                                .child(history.title.clone()),
                        )
                        .child(
                            h_flex()
                                .gap(px(6.))
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(mono.clone())
                                        .text_color(p.muted_foreground)
                                        .child(lang),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(mono.clone())
                                        .text_color(p.primary)
                                        .child(format!("v{versions}")),
                                ),
                        ),
                );
            }
        }

        list
    }

    pub(super) fn render_artifact_toolbar(
        &self,
        props: ArtifactToolbarProps<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ArtifactToolbarProps {
            rev,
            clamped_idx,
            view_mode,
            can_diff,
            hunk_count,
            active_hunk_idx,
            selected_range,
            p,
            mono,
        } = props;

        let mut bar = v_flex()
            .w_full()
            .min_w_0()
            .px(px(10.))
            .py(px(6.))
            .gap(px(6.))
            .border_b_1()
            .border_color(p.border_subtle)
            .bg(p.background.opacity(0.4));

        // Row 1: Segmented view mode buttons + Hunk navigation
        let mut top_row = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(6.));

        let mut modes = h_flex()
            .id("artifact-view-modes")
            .role(AccessRole::RadioGroup)
            .aria_label("Artifact view")
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(6.))
            .bg(p.muted)
            .border_1()
            .border_color(p.border);

        modes = modes.child(mode_segment_button(
            "artifact-mode-code",
            "Code",
            view_mode == ArtifactViewMode::Code,
            p,
            cx.listener(|this, _, _, cx| {
                this.state.artifact_pane.view_mode = ArtifactViewMode::Code;
                this.state.artifact_pane.clear_html_preview_state();
                cx.notify();
            }),
        ));

        if can_diff {
            let diff_label = if rev.kind == ArtifactKind::Diff {
                "Diff".to_owned()
            } else {
                format!("Diff vs v{clamped_idx}")
            };
            modes = modes.child(mode_segment_button(
                "artifact-mode-unified-diff",
                diff_label,
                view_mode == ArtifactViewMode::UnifiedDiff,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::UnifiedDiff;
                    this.state.artifact_pane.active_hunk_idx = 0;
                    this.state.artifact_pane.clear_html_preview_state();
                    cx.notify();
                }),
            ));
            modes = modes.child(mode_segment_button(
                "artifact-mode-split-diff",
                "Split Diff",
                view_mode == ArtifactViewMode::SplitDiff,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::SplitDiff;
                    this.state.artifact_pane.active_hunk_idx = 0;
                    this.state.artifact_pane.clear_html_preview_state();
                    cx.notify();
                }),
            ));
        }

        if rev.supports_preview() {
            modes = modes.child(mode_segment_button(
                "artifact-mode-preview",
                "Preview",
                view_mode == ArtifactViewMode::Preview,
                p,
                cx.listener(|this, _, _, cx| {
                    this.state.artifact_pane.view_mode = ArtifactViewMode::Preview;
                    this.state.artifact_pane.clear_html_preview_state();
                    cx.notify();
                }),
            ));
        }

        top_row = top_row.child(modes);

        if matches!(
            view_mode,
            ArtifactViewMode::UnifiedDiff | ArtifactViewMode::SplitDiff
        ) && hunk_count > 0
        {
            let cur_display = active_hunk_idx.min(hunk_count.saturating_sub(1)) + 1;
            top_row = top_row.child(
                h_flex()
                    .gap(px(2.))
                    .items_center()
                    .child(
                        Button::new("artifact-hunk-prev")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::ChevronUp)
                            .tooltip("Previous diff hunk (Alt+Up)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_diff_hunk(-1);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_family(mono)
                            .text_color(p.muted_foreground)
                            .whitespace_nowrap()
                            .child(format!("Hunk {cur_display}/{hunk_count}")),
                    )
                    .child(
                        Button::new("artifact-hunk-next")
                            .ghost()
                            .xsmall()
                            .min_w(MIN_POINTER_TARGET)
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::ChevronDown)
                            .tooltip("Next diff hunk (Alt+Down)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.step_diff_hunk(1);
                                cx.notify();
                            })),
                    ),
            );
        }

        // Row 2: Action buttons (Copy, Save…, Ask about selection)
        let ask_label = match selected_range {
            Some((lo, hi)) if lo == hi => format!("Ask about L{lo}"),
            Some((lo, hi)) => format!("Ask about L{lo}-L{hi}"),
            None => "Ask about selection".to_owned(),
        };

        let actions_row = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .justify_between()
            .gap(px(6.))
            .child(
                h_flex()
                    .gap(px(4.))
                    .items_center()
                    .child(
                        Button::new("artifact-pane-copy")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .tooltip("Copy full artifact text")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_active_artifact(cx);
                            })),
                    )
                    .child(
                        Button::new("artifact-pane-save")
                            .ghost()
                            .xsmall()
                            .icon(IconName::ExternalLink)
                            .label("Save…")
                            .tooltip("Save artifact to disk")
                            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                // The second click of a double click would save a second,
                                // numbered copy.
                                if event.click_count() > 1 {
                                    return;
                                }
                                this.save_active_artifact(cx);
                            })),
                    ),
            )
            .child(
                Button::new("artifact-pane-ask-selection")
                    .ghost()
                    .xsmall()
                    .label(ask_label)
                    .tooltip("Quote selected lines into composer")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.ask_about_artifact_selection(window, cx);
                    })),
            );

        bar = bar.child(top_row).child(actions_row);
        bar
    }
}

fn mode_segment_button(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    p: ShalePalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let label = label.into();
    div()
        .id(id)
        .a11y_radio(active)
        .aria_label(label.clone())
        .test_support()
        .px(px(8.))
        .py(px(3.))
        .rounded(px(4.))
        .text_size(px(11.))
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if active {
            p.foreground
        } else {
            p.muted_foreground
        })
        .bg(if active {
            p.elevated
        } else {
            gpui_kit::transparent_black()
        })
        .cursor_pointer()
        .tab_index(0)
        .shale_focus_ring(p)
        .whitespace_nowrap()
        .hover(|s| s.text_color(p.foreground))
        .on_click(on_click)
        .child(label)
}

pub(super) fn default_view_mode_for_revision(rev: &ArtifactRevision) -> ArtifactViewMode {
    match rev.kind {
        ArtifactKind::Diff => ArtifactViewMode::UnifiedDiff,
        ArtifactKind::Mermaid => ArtifactViewMode::Preview,
        _ => ArtifactViewMode::Code,
    }
}

fn kind_badge_label(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Html => "html",
        ArtifactKind::Svg => "svg",
        ArtifactKind::Mermaid => "mermaid",
        ArtifactKind::Diff => "diff",
        ArtifactKind::Code => "code",
    }
}

fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}
