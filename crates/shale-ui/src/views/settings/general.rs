//! Settings → General tab (send mode, display toggles, auto-title, privacy, and app updates).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, div, prelude::*, px,
};
use shale_core::{AppCommand, UpdateCheckStatus};

use crate::state::SendMode;
use crate::theme::{ShalePalette, platform_shortcut, tabular_mono_features};
use crate::views::ShaleRootView;

use super::settings_page_heading;

impl ShaleRootView {
    pub(super) fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let mono = cx.theme().mono_font_family.clone();
        let show_perf = self.state.show_perf_chip;
        let compact = self.state.compact_density;
        let send_mode = self.state.send_mode;
        let show_timestamps = self.state.show_timestamps;
        let active_font_px = self.state.ui_font_size_px().round() as u32;
        let update_status = self.state.update_check_status.clone();

        let send_mode_btn =
            |id: &'static str, label: &'static str, mode: SendMode, cx: &mut Context<Self>| {
                let active = send_mode == mode;
                div()
                    .id(id)
                    .test_support()
                    .aria_label(label)
                    .cursor_pointer()
                    .h(px(24.))
                    .px(px(10.))
                    .rounded(px(5.))
                    .flex()
                    .items_center()
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .when(active, |this| {
                        this.bg(p.background)
                            .border_1()
                            .border_color(p.input_border)
                            .text_color(p.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |this| {
                        this.text_color(p.muted_foreground)
                            .hover(|s| s.text_color(p.foreground))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_send_mode(mode, cx);
                    }))
                    .child(label)
            };

        let font_btn = |px_val: u32, cx: &mut Context<Self>| {
            let active = active_font_px == px_val;
            div()
                .id(SharedString::from(format!("font-size-{px_val}")))
                .test_support()
                .aria_label(format!("Font size {px_val}px"))
                .cursor_pointer()
                .h(px(24.))
                .px(px(8.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .whitespace_nowrap()
                .flex_shrink_0()
                .text_size(px(11.))
                .font_family(mono.clone())
                .font_features(tabular_mono_features())
                .when(active, |this| {
                    this.bg(p.background)
                        .border_1()
                        .border_color(p.input_border)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |this| {
                    this.text_color(p.muted_foreground)
                        .hover(|s| s.text_color(p.foreground))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_ui_font_px(px_val as f32, cx);
                }))
                .child(format!("{px_val}px"))
        };

        v_flex()
            .w_full()
            .gap(px(16.))
            .child(settings_page_heading(
                "General",
                "Composer send behavior, density, typography scale, and privacy-first updates.",
                p,
            ))
            .child(
                v_flex()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        // Send Mode segmented toggle
                        h_flex()
                            .p(px(14.))
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Composer send shortcut"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Choose whether Enter sends immediately or inserts a newline.",
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .h(px(28.))
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.elevated)
                                    .flex_shrink_0()
                                    .child(send_mode_btn(
                                        "send-mode-enter",
                                        "Enter sends",
                                        SendMode::EnterSends,
                                        cx,
                                    ))
                                    .child(send_mode_btn(
                                        "send-mode-mod-enter",
                                        platform_shortcut("⌘↵ sends", "Ctrl+↵ sends"),
                                        SendMode::ModEnterSends,
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        // UI Font Scale 12px–18px
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Interface font size"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(format!(
                                                "Scale prose & code size live ({} / {} / {}).",
                                                platform_shortcut("⌘+", "Ctrl++"),
                                                platform_shortcut("⌘-", "Ctrl+-"),
                                                platform_shortcut("⌘0", "Ctrl+0"),
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .h(px(28.))
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.elevated)
                                    .flex_shrink_0()
                                    .child(font_btn(12, cx))
                                    .child(font_btn(13, cx))
                                    .child(font_btn(14, cx))
                                    .child(font_btn(16, cx))
                                    .child(font_btn(18, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Compact row density"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Tighter padding across sidebar threads, chat turns, and inspector panels.",
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("general-compact-density")
                                    .small()
                                    .checked(compact)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.compact_density = *checked;
                                        this.persist_preferences();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Show live performance chip in title bar"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Show live memory usage and frame rate in the title bar.",
                                            ),
                                    ),
                            )
                            .child(
                                Switch::new("general-perf-chip")
                                    .small()
                                    .checked(show_perf)
                                    .on_change(cx.listener(|this, checked, window, cx| {
                                        this.set_show_perf_chip(*checked, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Show message timestamps"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child("Display time sent beside each message header."),
                                    ),
                            )
                            .child(
                                Switch::new("general-show-timestamps")
                                    .small()
                                    .checked(show_timestamps)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.show_timestamps = *checked;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child("Auto-title new conversations"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "Automatically summarize your first message into a short sidebar title.",
                                            ),
                                    ),
                            )
                            .child({
                                let mode = self.state.auto_title_mode;
                                let mode_btn = |target: shale_core::AutoTitleMode,
                                                id: &'static str,
                                                cx: &mut Context<Self>| {
                                    let active = mode == target;
                                    let btn = Button::new(id).xsmall().label(target.label());
                                    let btn = if active { btn.primary() } else { btn.outline() };
                                    btn.on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.auto_title_mode = target;
                                        this.state.auto_title_conversations =
                                            target != shale_core::AutoTitleMode::Off;
                                        this.persist_preferences();
                                        cx.notify();
                                    }))
                                };
                                h_flex()
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::Off,
                                        "general-auto-title-off",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::ActiveModel,
                                        "general-auto-title-active",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        shale_core::AutoTitleMode::FastModel,
                                        "general-auto-title-fast",
                                        cx,
                                    ))
                            }),
                    ),
            )
            .child({
                let update_result = self.state.update_check_result.clone();
                let status_color = match &update_result {
                    Some(UpdateCheckStatus::UpToDate { .. }) => p.success,
                    Some(UpdateCheckStatus::UpdateAvailable { .. }) => p.primary,
                    Some(UpdateCheckStatus::Error { .. }) => p.danger,
                    None => p.muted_foreground,
                };
                let release_meta = match &update_result {
                    Some(UpdateCheckStatus::UpdateAvailable {
                        tag,
                        release_url,
                        release_notes,
                        ..
                    }) => Some((tag.clone(), release_url.clone(), release_notes.clone())),
                    _ => None,
                };

                v_flex()
                    .id("settings-update-card")
                    .test_support()
                    .aria_label("Software updates")
                    .p(px(14.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .child(
                                v_flex()
                                    .gap(px(3.))
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        h_flex()
                                            .gap(px(8.))
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.foreground)
                                                    .child("Updates"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .font_family(mono.clone())
                                                    .font_features(tabular_mono_features())
                                                    .text_color(p.tertiary)
                                                    .child("v0.1.0"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("settings-update-status-text")
                                            .test_support()
                                            .aria_label(
                                                update_status.clone().unwrap_or_else(|| {
                                                    "100% local".into()
                                                }),
                                            )
                                            .text_size(px(12.))
                                            .text_color(status_color)
                                            .child(update_status.unwrap_or_else(|| {
                                                "100% local · Zero background telemetry or automatic update pings."
                                                    .into()
                                            })),
                                    ),
                            )
                            .child(
                                Button::new("settings-check-updates-btn")
                                    .outline()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .label("Check for updates")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update_check_result = None;
                                        this.state.update_check_status = Some(
                                            "Checking GitHub releases (SHA-256 verified)..."
                                                .into(),
                                        );
                                        this.emit_command(AppCommand::CheckForUpdates);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(release_meta, |this, (tag, release_url, notes)| {
                        this.child(
                            v_flex()
                                .id("settings-update-available-banner")
                                .test_support()
                                .aria_label(format!("Update available {tag}"))
                                .p(px(10.))
                                .gap(px(4.))
                                .rounded(px(6.))
                                .bg(p.primary.opacity(0.10))
                                .border_1()
                                .border_color(p.primary.opacity(0.35))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .font_family(mono.clone())
                                                .text_color(p.primary)
                                                .child(format!("Release {tag}")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .font_family(mono)
                                                .text_color(p.muted_foreground)
                                                .truncate()
                                                .child(release_url),
                                        ),
                                )
                                .when(!notes.trim().is_empty(), |el| {
                                    el.child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(p.muted_foreground)
                                            .child(notes),
                                    )
                                }),
                        )
                    })
            })
    }
}
