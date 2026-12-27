//! General settings tab.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, div, prelude::*, px,
};
use shale_core::{
    AppCommand, AutoContextMode, AutoTitleMode, MAX_AUTO_COMPACT_THRESHOLD_PCT,
    MAX_MAX_TOOL_ROUNDS, MIN_AUTO_COMPACT_THRESHOLD_PCT, MIN_MAX_TOOL_ROUNDS, NotificationDuration,
    UiLocale, UpdateCheckStatus, UpdateDownloadStatus,
};

use crate::i18n::Translate as _;
use crate::state::SendMode;
use crate::theme::{ShaleFocusRingExt as _, ShalePalette, tabular_mono_features};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::model_markdown::{describe_destination, open_verified_release_url};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView};

use super::settings_page_heading;

/// Display version shown in the Settings -> General Updates card.
const APP_VERSION_DISPLAY: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// GPUI cannot tell whether the system blocks notifications, so the setting says where to look.
const SYSTEM_NOTIFICATIONS_HELP: &str = if cfg!(target_os = "macos") {
    "macOS asks for permission at the first one. If none appear, allow notifications for Shale in System Settings."
} else {
    "If none appear, check that your system settings allow notifications for Shale."
};

impl ShaleRootView {
    pub(super) fn render_settings_general(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let mono = cx.theme().mono_font_family.clone();
        let show_perf = self.state.show_perf_chip;
        let compact = self.state.compact_density;
        let send_mode = self.state.send_mode;
        let show_timestamps = self.state.show_timestamps;
        let active_font_px = self.state.ui_font_size_px().round() as u32;
        // The reducer also keeps an English summary; its presence without a result
        // means that a check is still running.
        let update_status = match &self.state.update_check_result {
            Some(UpdateCheckStatus::UpToDate { current_version }) => Some(l.t_with(
                "general-updates-current",
                &[("version", current_version.as_str().into())],
            )),
            Some(UpdateCheckStatus::UpdateAvailable {
                latest_version,
                tag,
                ..
            }) => Some(l.t_with(
                "general-updates-found",
                &[
                    ("version", latest_version.as_str().into()),
                    ("tag", tag.as_str().into()),
                ],
            )),
            Some(UpdateCheckStatus::Error { message }) => Some(l.t_with(
                "general-updates-failed",
                &[("message", message.as_str().into())],
            )),
            None => self
                .state
                .update_check_status
                .as_ref()
                .map(|_| l.t("general-updates-checking")),
        };

        let send_mode_btn =
            |id: &'static str, shortcut: String, mode: SendMode, cx: &mut Context<Self>| {
                let active = send_mode == mode;
                let label = l.t_with(
                    "general-send-with",
                    &[("shortcut", shortcut.as_str().into())],
                );
                div()
                    .id(id)
                    .a11y_radio(active)
                    .test_support()
                    .aria_label(label.clone())
                    .cursor_pointer()
                    .tab_index(0)
                    .shale_focus_ring(p)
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
                .a11y_radio(active)
                .test_support()
                .aria_label(l.t_with("general-font-size-option", &[("size", px_val.into())]))
                .cursor_pointer()
                .tab_index(0)
                .shale_focus_ring(p)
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
                l.t("settings-tab-general"),
                l.t("general-subtitle"),
                p,
            ))
            .child(
                v_flex()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(self.render_language_setting(cx))
                    .child(
                        // Send Mode segmented toggle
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
                                            .child(l.t("general-send")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-send-desc")),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("settings-send-mode")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-send"))
                                    .h(px(28.))
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(6.))
                                    .bg(p.elevated)
                                    .flex_shrink_0()
                                    .child(send_mode_btn(
                                        "send-mode-enter",
                                        "Enter".to_owned(),
                                        SendMode::EnterSends,
                                        cx,
                                    ))
                                    .child(send_mode_btn(
                                        "send-mode-mod-enter",
                                        crate::actions::live_shortcut_label(
                                            cx,
                                            &crate::actions::SendPrompt,
                                        )
                                        .unwrap_or_else(|| "—".to_owned()),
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
                                            .child(l.t("general-font-size")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t_with(
                                                "general-font-size-desc",
                                                &[
                                                    (
                                                        "increase",
                                                        crate::actions::live_shortcut_label(
                                                            cx,
                                                            &crate::actions::ZoomIn,
                                                        )
                                                        .unwrap_or_else(|| "—".to_owned())
                                                        .into(),
                                                    ),
                                                    (
                                                        "decrease",
                                                        crate::actions::live_shortcut_label(
                                                            cx,
                                                            &crate::actions::ZoomOut,
                                                        )
                                                        .unwrap_or_else(|| "—".to_owned())
                                                        .into(),
                                                    ),
                                                    (
                                                        "reset",
                                                        crate::actions::live_shortcut_label(
                                                            cx,
                                                            &crate::actions::ZoomReset,
                                                        )
                                                        .unwrap_or_else(|| "—".to_owned())
                                                        .into(),
                                                    ),
                                                ],
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("settings-font-size")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-font-size"))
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
                                            .child(l.t("general-density")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-density-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-compact-density")
                                    .small()
                                    .checked(compact)
                                    .accessibility_label(l.t("general-density"))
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
                                            .child(l.t("general-perf")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-perf-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-perf-chip")
                                    .small()
                                    .checked(show_perf)
                                    .accessibility_label(l.t("general-perf"))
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
                                            .child(l.t("general-timestamps")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-timestamps-desc")),
                                    ),
                            )
                            .child(
                                Switch::new("general-show-timestamps")
                                    .small()
                                    .checked(show_timestamps)
                                    .accessibility_label(l.t("general-timestamps"))
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.change_preference(
                                            shale_core::PreferenceChange::ShowTimestamps(*checked),
                                            cx,
                                        );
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
                                            .child("Reopen last chat at launch"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child("When off, Shale starts with a new chat."),
                                    ),
                            )
                            .child(
                                Switch::new("general-restore-last-chat")
                                    .small()
                                    .accessibility_label("Reopen last chat at launch")
                                    .checked(self.state.restore_last_conversation)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.set_restore_last_conversation(*checked, cx);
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
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-auto-title")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-auto-title-desc")),
                                    ),
                            )
                            .child({
                                let mode = self.state.auto_title_mode;
                                let mode_btn =
                                    |target: shale_core::AutoTitleMode,
                                     id: &'static str,
                                     cx: &mut Context<Self>| {
                                        let active = mode == target;
                                        let btn = Button::new(id)
                                            .xsmall()
                                            .max_w_full()
                                            .label(l.t(auto_title_message_key(target)));
                                        let btn =
                                            if active { btn.primary() } else { btn.outline() }
                                        .role(AccessRole::RadioButton)
                                        .toggled(active);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.auto_title_mode = target;
                                            this.state.auto_title_conversations =
                                                target != shale_core::AutoTitleMode::Off;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .id("settings-auto-title-mode")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-auto-title"))
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_wrap()
                                    .min_w_0()
                                    .max_w_full()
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
                                            .child(l.t("general-response-wait")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-response-wait-desc")),
                                    ),
                            )
                            .child({
                                let current = self.state.response_header_timeout_secs;
                                let wait_btn =
                                    |minutes: u32, id: &'static str, cx: &mut Context<Self>| {
                                        let secs = minutes * 60;
                                        let btn = Button::new(id)
                                            .xsmall()
                                            .label(format!("{minutes} min"));
                                        let btn = if current == secs {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                    .role(AccessRole::RadioButton)
                                    .toggled(current == secs);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.response_header_timeout_secs = secs;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .id("general-response-wait")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-response-wait"))
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(wait_btn(2, "general-response-wait-2", cx))
                                    .child(wait_btn(5, "general-response-wait-5", cx))
                                    .child(wait_btn(10, "general-response-wait-10", cx))
                                    .child(wait_btn(30, "general-response-wait-30", cx))
                            }),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-max-tool-rounds")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t_with(
                                                "general-max-tool-rounds-desc",
                                                &[
                                                    ("min", MIN_MAX_TOOL_ROUNDS.to_string().into()),
                                                    ("max", MAX_MAX_TOOL_ROUNDS.to_string().into()),
                                                ],
                                            )),
                                    ),
                            )
                            .child({
                                let current = self
                                    .state
                                    .max_tool_rounds
                                    .clamp(MIN_MAX_TOOL_ROUNDS, MAX_MAX_TOOL_ROUNDS);
                                let preset_btn =
                                    |rounds: u32, id: &'static str, cx: &mut Context<Self>| {
                                        let btn = Button::new(id)
                                            .xsmall()
                                            .label(rounds.to_string());
                                        let btn = if current == rounds {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                        .role(AccessRole::RadioButton)
                                        .toggled(current == rounds);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.max_tool_rounds = rounds
                                                .clamp(MIN_MAX_TOOL_ROUNDS, MAX_MAX_TOOL_ROUNDS);
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .gap(px(8.))
                                    .items_center()
                                    .flex_wrap()
                                    .flex_shrink_0()
                                    .child(
                                        h_flex()
                                            .id("general-max-tool-rounds")
                                            .role(AccessRole::RadioGroup)
                                            .aria_label(l.t("general-max-tool-rounds"))
                                            .gap(px(4.))
                                            .items_center()
                                            .child(preset_btn(5, "general-max-tool-rounds-5", cx))
                                            .child(preset_btn(10, "general-max-tool-rounds-10", cx))
                                            .child(preset_btn(25, "general-max-tool-rounds-25", cx))
                                            .child(preset_btn(50, "general-max-tool-rounds-50", cx))
                                            .child(preset_btn(
                                                100,
                                                "general-max-tool-rounds-100",
                                                cx,
                                            )),
                                    )
                                    .child(
                                        h_flex()
                                            .gap(px(4.))
                                            .items_center()
                                            .child(
                                                Button::new("general-max-tool-rounds-dec")
                                                    .outline()
                                                    .xsmall()
                                                    .label("-")
                                                    .disabled(current <= MIN_MAX_TOOL_ROUNDS)
                                                    .accessibility_label(
                                                        l.t("general-max-tool-rounds-dec"),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.max_tool_rounds = this
                                                            .state
                                                            .max_tool_rounds
                                                            .saturating_sub(1)
                                                            .clamp(
                                                                MIN_MAX_TOOL_ROUNDS,
                                                                MAX_MAX_TOOL_ROUNDS,
                                                            );
                                                        this.persist_preferences();
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(
                                                div()
                                                    .id("general-max-tool-rounds-val")
                                                    .test_support()
                                                    .a11y_static_text(l.t_with(
                                                        "general-max-tool-rounds-value",
                                                        &[("count", current.to_string().into())],
                                                    ))
                                                    .w(px(36.))
                                                    .text_center()
                                                    .text_size(px(11.5))
                                                    .font_family(mono.clone())
                                                    .font_features(tabular_mono_features())
                                                    .text_color(p.foreground)
                                                    .child(current.to_string()),
                                            )
                                            .child(
                                                Button::new("general-max-tool-rounds-inc")
                                                    .outline()
                                                    .xsmall()
                                                    .label("+")
                                                    .disabled(current >= MAX_MAX_TOOL_ROUNDS)
                                                    .accessibility_label(
                                                        l.t("general-max-tool-rounds-inc"),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.max_tool_rounds = this
                                                            .state
                                                            .max_tool_rounds
                                                            .saturating_add(1)
                                                            .clamp(
                                                                MIN_MAX_TOOL_ROUNDS,
                                                                MAX_MAX_TOOL_ROUNDS,
                                                            );
                                                        this.persist_preferences();
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                            }),
                    )
                    .child(
                        h_flex()
                            .p(px(14.))
                            .border_t_1()
                            .border_color(p.border_subtle)
                            .items_center()
                            .justify_between()
                            .gap(px(12.))
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap(px(2.))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.foreground)
                                            .child(l.t("general-auto-context")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(l.t("general-auto-context-desc")),
                                    ),
                            )
                            .child({
                                let mode = self.state.auto_context_mode;
                                let mode_btn =
                                    |target: AutoContextMode,
                                     id: &'static str,
                                     label_key: &'static str,
                                     cx: &mut Context<Self>| {
                                        let active = mode == target;
                                        let btn = Button::new(id).xsmall().label(l.t(label_key));
                                        let btn = if active {
                                            btn.primary()
                                        } else {
                                            btn.outline()
                                        }
                                        .role(AccessRole::RadioButton)
                                        .toggled(active);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.auto_context_mode = target;
                                            if target != AutoContextMode::Off {
                                                this.state.clear_over_context_confirm();
                                            }
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
                                    };
                                h_flex()
                                    .id("general-auto-context-mode")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label(l.t("general-auto-context"))
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_wrap()
                                    .flex_shrink_0()
                                    .child(mode_btn(
                                        AutoContextMode::Off,
                                        "general-auto-context-off",
                                        "general-auto-context-off",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        AutoContextMode::AutoCompact,
                                        "general-auto-context-compact",
                                        "general-auto-context-compact",
                                        cx,
                                    ))
                                    .child(mode_btn(
                                        AutoContextMode::DropOldest,
                                        "general-auto-context-drop",
                                        "general-auto-context-drop",
                                        cx,
                                    ))
                            }),
                    )
                    .when(
                        self.state.auto_context_mode == AutoContextMode::AutoCompact,
                        |this| {
                            let current = self.state.auto_compact_threshold_pct.clamp(
                                MIN_AUTO_COMPACT_THRESHOLD_PCT,
                                MAX_AUTO_COMPACT_THRESHOLD_PCT,
                            );
                            let pct_btn = |pct: u8, id: &'static str, cx: &mut Context<Self>| {
                                let active = current == pct;
                                let btn = Button::new(id).xsmall().label(format!("{pct}%"));
                                let btn = if active { btn.primary() } else { btn.outline() }
                                    .role(AccessRole::RadioButton)
                                    .toggled(active);
                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.auto_compact_threshold_pct = pct.clamp(
                                        MIN_AUTO_COMPACT_THRESHOLD_PCT,
                                        MAX_AUTO_COMPACT_THRESHOLD_PCT,
                                    );
                                    this.persist_preferences();
                                    cx.notify();
                                }))
                            };
                            this.child(
                                h_flex()
                                    .p(px(14.))
                                    .border_t_1()
                                    .border_color(p.border_subtle)
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.))
                                    .flex_wrap()
                                    .child(
                                        v_flex()
                                            .gap(px(2.))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(px(13.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.foreground)
                                                    .child(l.t("general-auto-compact-threshold")),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(p.muted_foreground)
                                                    .child(l.t(
                                                        "general-auto-compact-threshold-desc",
                                                    )),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .id("general-auto-compact-threshold")
                                            .role(AccessRole::RadioGroup)
                                            .aria_label(l.t("general-auto-compact-threshold"))
                                            .gap(px(4.))
                                            .items_center()
                                            .flex_wrap()
                                            .flex_shrink_0()
                                            .child(pct_btn(
                                                75,
                                                "general-auto-compact-threshold-75",
                                                cx,
                                            ))
                                            .child(pct_btn(
                                                85,
                                                "general-auto-compact-threshold-85",
                                                cx,
                                            ))
                                            .child(pct_btn(
                                                90,
                                                "general-auto-compact-threshold-90",
                                                cx,
                                            ))
                                            .child(pct_btn(
                                                95,
                                                "general-auto-compact-threshold-95",
                                                cx,
                                            )),
                                    ),
                            )
                        },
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
                                            .child("Notification duration"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "How long messages stay on screen. Past ones are under Recent Notifications in the Command Palette.",
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .id("general-notification-duration")
                                    .role(AccessRole::RadioGroup)
                                    .aria_label("Notification duration")
                                    .gap(px(4.))
                                    .items_center()
                                    .flex_shrink_0()
                                    .children(NotificationDuration::ALL.map(|target| {
                                        let id = match target {
                                            NotificationDuration::Standard => {
                                                "general-notification-duration-standard"
                                            }
                                            NotificationDuration::Extended => {
                                                "general-notification-duration-extended"
                                            }
                                            NotificationDuration::UntilDismissed => {
                                                "general-notification-duration-until-dismissed"
                                            }
                                        };
                                        let active = self.state.notification_duration == target;
                                        let btn = Button::new(id).xsmall().label(target.label());
                                        let btn = if active { btn.primary() } else { btn.outline() }
                                            .role(AccessRole::RadioButton)
                                            .toggled(active);
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.notification_duration = target;
                                            this.persist_preferences();
                                            cx.notify();
                                        }))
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
                                            .child("System notifications"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(
                                                "While another app is in front, tell me when a reply or Arena run ends or a tool needs approval. Never includes message text.",
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("system-notifications-help")
                                            .test_support()
                                            .a11y_static_text(SYSTEM_NOTIFICATIONS_HELP)
                                            .text_size(px(12.))
                                            .text_color(p.muted_foreground)
                                            .child(SYSTEM_NOTIFICATIONS_HELP),
                                    ),
                            )
                            .child(
                                Switch::new("general-system-notifications")
                                    .small()
                                    .accessibility_label("System notifications")
                                    .checked(self.state.system_notifications)
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.state.system_notifications = *checked;
                                        this.persist_preferences();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(self.render_updates_card(p, l, mono, update_status, cx))
            // Last, because it is by far the tallest card of the page.
            .child(self.render_voice_settings(cx))
    }

    #[inline(never)]
    fn render_updates_card(
        &self,
        p: ShalePalette,
        l: UiLocale,
        mono: SharedString,
        update_status: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let update_result = self.state.update_check_result.clone();
        let status_color = match &update_result {
            Some(UpdateCheckStatus::UpToDate { .. }) => p.success,
            Some(UpdateCheckStatus::UpdateAvailable { .. }) => p.primary,
            Some(UpdateCheckStatus::Error { .. }) => p.danger,
            None => p.muted_foreground,
        };
        let available_release = match &update_result {
            Some(UpdateCheckStatus::UpdateAvailable {
                latest_version,
                tag,
                release_url,
                release_notes,
                asset_name,
                asset_url,
                expected_sha256,
                ..
            }) => Some(UpdateAvailableDisplay {
                latest_version: latest_version.clone(),
                tag: tag.clone(),
                release_url: release_url.clone(),
                release_notes: release_notes.clone(),
                asset_name: asset_name.clone(),
                asset_url: asset_url.clone(),
                expected_sha256: expected_sha256.clone(),
            }),
            _ => None,
        };

        v_flex()
            .id("settings-update-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("general-updates-label"))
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
                                            .child(l.t("general-updates")),
                                    )
                                    .child(
                                        div()
                                            .id("settings-update-version")
                                            .test_support()
                                            .a11y_static_text(APP_VERSION_DISPLAY)
                                            .text_size(px(11.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .font_family(mono.clone())
                                            .font_features(tabular_mono_features())
                                            .text_color(p.tertiary)
                                            .child(APP_VERSION_DISPLAY),
                                    ),
                            )
                            .child(
                                div()
                                    .id("settings-update-status-text")
                                    .test_support()
                                    .a11y_static_text(
                                        update_status
                                            .clone()
                                            .unwrap_or_else(|| l.t("general-updates-local")),
                                    )
                                    .text_size(px(12.))
                                    .text_color(status_color)
                                    .child(
                                        update_status
                                            .unwrap_or_else(|| l.t("general-updates-local-desc")),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("settings-check-updates-btn")
                            .outline()
                            .small()
                            .min_h(MIN_POINTER_TARGET)
                            .icon(IconName::RefreshCw)
                            .label(l.t("general-updates-check"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update_check_result = None;
                                this.state.update_download_status = None;
                                this.state.update_check_status =
                                    Some("Checking GitHub releases (SHA-256 verified)…".into());
                                this.emit_command(AppCommand::CheckForUpdates);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(l.t("general-updates-startup")),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child(l.t("general-updates-startup-desc")),
                            ),
                    )
                    .child(
                        Switch::new("general-check-updates-on-startup")
                            .small()
                            .accessibility_label(l.t("general-updates-startup"))
                            .checked(self.state.check_updates_on_startup)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.state.check_updates_on_startup = *checked;
                                this.persist_preferences();
                                cx.notify();
                            })),
                    ),
            )
            .when_some(available_release, |this, release| {
                this.child(self.render_update_available_banner(p, l, mono, release, cx))
            })
    }

    #[inline(never)]
    fn render_update_available_banner(
        &self,
        p: ShalePalette,
        l: UiLocale,
        mono: SharedString,
        release: UpdateAvailableDisplay,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let download_status = self.state.update_download_status.clone();
        let in_progress = matches!(
            download_status,
            Some(UpdateDownloadStatus::Downloading { .. } | UpdateDownloadStatus::Verifying { .. })
        );
        let verified_path = match &download_status {
            Some(UpdateDownloadStatus::Verified { file_path, .. }) => Some(file_path.clone()),
            _ => None,
        };
        let has_verified_path = verified_path.is_some();
        let downloadable = match (
            &release.asset_name,
            &release.asset_url,
            &release.expected_sha256,
        ) {
            (Some(name), Some(url), Some(sha)) => Some((
                release.latest_version.clone(),
                name.clone(),
                url.clone(),
                sha.clone(),
            )),
            _ => None,
        };
        let download_status_line = download_status
            .as_ref()
            .map(|status| format_download_status(status, l, p));

        let open_url = release.release_url;
        let has_release_url = !open_url.trim().is_empty();
        let release_tooltip = describe_destination(&open_url);

        v_flex()
            .id("settings-update-available-banner")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t_with(
                "general-updates-available",
                &[("tag", release.tag.as_str().into())],
            ))
            .p(px(10.))
            .gap(px(8.))
            .rounded(px(6.))
            .bg(p.primary.opacity(0.10))
            .border_1()
            .border_color(p.primary.opacity(0.35))
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_family(mono.clone())
                            .text_color(p.primary_on_tint)
                            .child(l.t_with(
                                "general-updates-release",
                                &[("tag", release.tag.as_str().into())],
                            )),
                    )
                    .when(has_release_url, |el| {
                        el.child(
                            Button::new("settings-update-open-release-btn")
                                .outline()
                                .small()
                                .min_h(MIN_POINTER_TARGET)
                                .icon(IconName::ExternalLink)
                                .label(l.t("general-updates-open-release"))
                                .tooltip(release_tooltip)
                                .on_click(move |event, window, cx| {
                                    open_verified_release_url(&open_url, event, window, cx);
                                }),
                        )
                    }),
            )
            .when_some(release.asset_name, |el, name| {
                let installer_text = l.t_with(
                    "general-updates-installer",
                    &[("name", name.as_str().into())],
                );
                el.child(
                    div()
                        .id("settings-update-asset-name")
                        .test_support()
                        .a11y_static_text(installer_text.clone())
                        .text_size(px(11.5))
                        .font_family(mono.clone())
                        .text_color(p.foreground)
                        .child(installer_text),
                )
            })
            .when_some(release.expected_sha256, |el, digest| {
                let short_sha = truncate_sha256_preview(&digest);
                let full_sha_text = format!("SHA-256: {digest}");
                let short_sha_text = format!("SHA-256: {short_sha}");
                el.child(
                    h_flex()
                        .gap(px(8.))
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .child(
                            div()
                                .id("settings-update-sha256-text")
                                .test_support()
                                .a11y_static_text(full_sha_text)
                                .text_size(px(11.))
                                .font_family(mono)
                                .font_features(tabular_mono_features())
                                .text_color(p.muted_foreground)
                                .child(short_sha_text),
                        )
                        .child(
                            Button::new("settings-update-copy-sha256-btn")
                                .outline()
                                .small()
                                .min_h(MIN_POINTER_TARGET)
                                .icon(IconName::Copy)
                                .label(l.t("general-updates-copy-sha256"))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        digest.clone(),
                                    ));
                                }),
                        ),
                )
            })
            .when(
                in_progress || has_verified_path || downloadable.is_some(),
                |el| {
                    el.child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .flex_wrap()
                            .when(in_progress, |row| {
                                row.child(
                                    Button::new("settings-update-cancel-download-btn")
                                        .outline()
                                        .small()
                                        .min_h(MIN_POINTER_TARGET)
                                        .icon(IconName::Close)
                                        .label(l.t("general-updates-cancel-download"))
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.emit_command(AppCommand::CancelUpdateDownload);
                                        })),
                                )
                            })
                            .when(!in_progress, |row| {
                                row.when_some(verified_path, |row, file_path| {
                                    row.child(
                                        Button::new("settings-update-reveal-btn")
                                            .outline()
                                            .small()
                                            .min_h(MIN_POINTER_TARGET)
                                            .icon(IconName::FolderOpen)
                                            .label(l.t("general-updates-reveal-file"))
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.emit_command(
                                                    AppCommand::RevealVerifiedUpdate {
                                                        file_path: file_path.clone(),
                                                    },
                                                );
                                            })),
                                    )
                                })
                                .when(!has_verified_path, |row| {
                                    row.when_some(
                                        downloadable,
                                        |row, (version, asset_name, asset_url, expected_sha256)| {
                                            row.child(
                                                Button::new("settings-update-download-btn")
                                                    .primary()
                                                    .small()
                                                    .min_h(MIN_POINTER_TARGET)
                                                    .icon(IconName::Inbox)
                                                    .label(l.t("general-updates-download-verify"))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.state.update_download_status = Some(
                                                            UpdateDownloadStatus::Downloading {
                                                                version: version.clone(),
                                                                asset_name: asset_name.clone(),
                                                                downloaded_bytes: 0,
                                                                total_bytes: None,
                                                            },
                                                        );
                                                        this.emit_command(
                                                            AppCommand::DownloadVerifiedUpdate {
                                                                version: version.clone(),
                                                                asset_name: asset_name.clone(),
                                                                asset_url: asset_url.clone(),
                                                                expected_sha256: expected_sha256
                                                                    .clone(),
                                                            },
                                                        );
                                                        cx.notify();
                                                    })),
                                            )
                                        },
                                    )
                                })
                            }),
                    )
                },
            )
            .when_some(download_status_line, |el, (status_text, status_color)| {
                el.child(
                    div()
                        .id("settings-update-download-status")
                        .test_support()
                        .a11y_static_text(status_text.clone())
                        .text_size(px(11.5))
                        .text_color(status_color)
                        .child(status_text),
                )
            })
            .when(!release.release_notes.trim().is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(release.release_notes),
                )
            })
    }
}

struct UpdateAvailableDisplay {
    latest_version: String,
    tag: String,
    release_url: String,
    release_notes: String,
    asset_name: Option<String>,
    asset_url: Option<String>,
    expected_sha256: Option<String>,
}

fn truncate_sha256_preview(digest: &str) -> String {
    let trimmed = digest.trim();
    let total = trimmed.chars().count();
    if total <= 24 {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(16).collect();
    let suffix: String = trimmed.chars().skip(total - 8).collect();
    format!("{prefix}…{suffix}")
}

fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

fn format_download_status(
    status: &UpdateDownloadStatus,
    l: UiLocale,
    p: ShalePalette,
) -> (SharedString, gpui_kit::Hsla) {
    match status {
        UpdateDownloadStatus::Downloading {
            downloaded_bytes,
            total_bytes,
            ..
        } => {
            let text = if *downloaded_bytes == 0 {
                l.t("general-updates-downloading")
            } else if let Some(total) = total_bytes {
                let received = format_byte_size(*downloaded_bytes);
                let total_str = format_byte_size(*total);
                l.t_with(
                    "general-updates-downloading-progress",
                    &[
                        ("received", received.as_str().into()),
                        ("total", total_str.as_str().into()),
                    ],
                )
            } else {
                let received = format_byte_size(*downloaded_bytes);
                l.t_with(
                    "general-updates-downloading-bytes",
                    &[("received", received.as_str().into())],
                )
            };
            (text, p.muted_foreground)
        }
        UpdateDownloadStatus::Verifying { .. } => (l.t("general-updates-verifying"), p.primary),
        UpdateDownloadStatus::Verified { file_path, .. } => (
            l.t_with(
                "general-updates-verified",
                &[("path", file_path.as_str().into())],
            ),
            p.success,
        ),
        UpdateDownloadStatus::Cancelled { .. } => (
            l.t("general-updates-download-cancelled"),
            p.muted_foreground,
        ),
        UpdateDownloadStatus::Failed { message, .. } => (
            l.t_with(
                "general-updates-download-failed",
                &[("message", message.as_str().into())],
            ),
            p.danger,
        ),
    }
}

fn auto_title_message_key(mode: AutoTitleMode) -> &'static str {
    match mode {
        AutoTitleMode::Off => "general-auto-title-off",
        AutoTitleMode::ActiveModel => "general-auto-title-active",
        AutoTitleMode::FastModel => "general-auto-title-fast",
    }
}
