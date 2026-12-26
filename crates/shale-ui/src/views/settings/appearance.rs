//! Settings tab for themes, text sizes and motion.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, NotificationLevel, ShaleThemeTokens, import_zed_theme_json};

use crate::i18n::{LocaleFormat as _, Translate as _};
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, builtin_all_themes, tabular_mono_features,
};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};

use super::settings_page_heading;
use super::theme_tiles::{theme_preview_tile, theme_tile_id};

/// What the zoom setting in Appearance applies to.
const UI_ZOOM_SCOPE: &str = "Scales the title bar, sidebar, Settings navigation, messages, \
    tool calls, composer, and buttons (85%–140%). Diagrams keep their drawn size.";

impl ShaleRootView {
    /// Parses the pasted Zed theme in the background, then applies its first variant and asks the
    /// engine to save all of them. The engine reports the colors that had to be corrected.
    fn import_pasted_zed_theme(&mut self, cx: &mut Context<Self>) {
        if self.zed_theme_import_task.is_some() {
            return;
        }
        let json = self
            .zed_theme_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        self.zed_theme_import_task = Some(cx.spawn(async move |this, cx| {
            let (parsed, json) = cx
                .background_executor()
                .spawn(async move { (import_zed_theme_json(&json), json) })
                .await;
            // Fails only if the window was closed in the meantime.
            let _ = this.update(cx, |this, cx| {
                this.zed_theme_import_task = None;
                match parsed {
                    Ok(themes) => this.adopt_imported_themes(themes, json, cx),
                    Err(err) => this.state.push_notification(
                        NotificationLevel::Error,
                        this.state.language.t("appearance-invalid"),
                        err.to_string(),
                    ),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn adopt_imported_themes(
        &mut self,
        themes: Vec<ShaleThemeTokens>,
        json: String,
        cx: &mut Context<Self>,
    ) {
        let first = themes.first().cloned();
        for theme in themes {
            if let Some(slot) = self
                .state
                .custom_themes
                .iter_mut()
                .find(|existing| existing.name == theme.name)
            {
                *slot = theme;
            } else {
                self.state.custom_themes.push(theme);
            }
        }
        self.emit_command(AppCommand::ImportZedTheme { json });
        let l = self.state.language;
        if let Some(first) = first {
            self.apply_named_theme(first, cx);
        }
        self.state.push_notification(
            NotificationLevel::Success,
            l.t("appearance-applied"),
            l.t_with(
                "appearance-applied-body",
                &[("name", self.state.active_theme_name.as_str().into())],
            ),
        );
    }

    pub(super) fn render_settings_appearance(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        // Mark the theme on screen, which is a built-in one if the saved theme is unavailable.
        let active_name = self.state.effective_theme().name;
        let custom_themes = self.state.custom_themes.clone();
        let vw: f32 = window.viewport_size().width.into();
        let cols_per_row = if vw < 1160.0 { 2 } else { 4 };

        let all_themes = builtin_all_themes();
        let mut grid = v_flex()
            .id("settings-theme-grid")
            .role(AccessRole::RadioGroup)
            .aria_label("Built-in themes")
            .w_full()
            .gap(px(12.));
        for chunk in all_themes.chunks(cols_per_row) {
            let mut row = h_flex().w_full().gap(px(12.)).items_stretch();
            for tokens in chunk {
                let tile_id = theme_tile_id(&tokens.name);
                let selected = self.is_theme_chosen(&tokens.name, &active_name);
                let tokens_clone = tokens.clone();
                let tile_label = l.t_with(
                    "appearance-theme-tile",
                    &[("name", tokens.name.as_str().into())],
                );
                row = row.child(
                    theme_preview_tile(tile_id, tokens, selected, l, p)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_theme(tokens_clone.clone(), cx);
                        }))
                        .test_support()
                        .a11y_radio(selected)
                        .aria_label(tile_label),
                );
            }
            if chunk.len() < cols_per_row {
                for _ in 0..(cols_per_row - chunk.len()) {
                    row = row.child(div().flex_1());
                }
            }
            grid = grid.child(row);
        }

        let mut custom_row = h_flex()
            .id("settings-custom-themes")
            .role(AccessRole::RadioGroup)
            .aria_label("Custom themes")
            .gap(px(10.))
            .flex_wrap();
        for theme in custom_themes {
            let name = theme.name.clone();
            let selected = self.is_theme_chosen(&name, &active_name);
            let theme_clone = theme;
            custom_row = custom_row.child(
                div()
                    .id(SharedString::from(format!("custom-theme-pill-{name}")))
                    .a11y_radio(selected)
                    .aria_label(format!("Theme {name}"))
                    .cursor_pointer()
                    .tab_index(0)
                    .shale_focus_ring(p)
                    .px(px(12.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(if selected { p.primary } else { p.border })
                    .bg(if selected {
                        p.primary.opacity(0.12)
                    } else {
                        p.surface
                    })
                    .text_size(px(12.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.foreground)
                    .whitespace_nowrap()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_theme(theme_clone.clone(), cx);
                    }))
                    .child(name),
            );
        }

        let mono = cx.theme().mono_font_family.clone();
        let prose_px = self.state.prose_size_px;
        let code_px = self.state.code_size_px;
        let line_height = self.state.line_height;
        let zoom_pct = (self.state.ui_font_scale * 100.0).round() as u32;
        let reduced_motion = self.state.reduced_motion;
        let focus_rings = self.state.always_visible_focus_rings;
        let theme_count = all_themes.len();

        let typography_card = v_flex()
            .id("settings-typography-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-typography-label"))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .p(px(14.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(l.t("appearance-typography")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-typography-desc")),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("appearance-prose")),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("prose-size-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-prose-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_prose_size_px(this.state.prose_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("prose-size-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-prose-value",
                                        &[("size", format!("{prose_px:.0}").into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{:.0}px", prose_px)),
                            )
                            .child(
                                Button::new("prose-size-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-prose-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_prose_size_px(this.state.prose_size_px + 1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t("appearance-code")),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("code-size-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-code-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_code_size_px(this.state.code_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("code-size-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-code-value",
                                        &[("size", format!("{code_px:.0}").into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{:.0}px", code_px)),
                            )
                            .child(
                                Button::new("code-size-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-code-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_code_size_px(this.state.code_size_px + 1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(p.border_subtle)
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(l.t_with(
                                "appearance-line-height",
                                &[
                                    ("min", l.decimal(1.3, 2).into()),
                                    ("max", l.decimal(1.9, 2).into()),
                                ],
                            )),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("line-height-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-line-height-dec"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_line_height(this.state.line_height - 0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("line-height-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-line-height-value",
                                        &[("value", l.decimal(line_height.into(), 2).into())],
                                    ))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(l.decimal(line_height.into(), 2)),
                            )
                            .child(
                                Button::new("line-height-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-line-height-inc"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_line_height(this.state.line_height + 0.05, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px(px(14.))
                    .py(px(10.))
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
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.foreground)
                                    .child(
                                        l.t_with(
                                            "appearance-zoom",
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
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted_foreground)
                                    .child(UI_ZOOM_SCOPE),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child(
                                Button::new("ui-zoom-dec")
                                    .outline()
                                    .xsmall()
                                    .label("-")
                                    .accessibility_label(l.t("appearance-zoom-out"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(-0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("ui-zoom-val")
                                    .test_support()
                                    .a11y_static_text(l.t_with(
                                        "appearance-zoom-value",
                                        &[("percent", l.percent(zoom_pct.into()).into())],
                                    ))
                                    .w(px(46.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(l.percent(zoom_pct.into())),
                            )
                            .child(
                                Button::new("ui-zoom-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label(l.t("appearance-zoom-in"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(0.05, cx);
                                    })),
                            )
                            .child(
                                Button::new("ui-zoom-reset")
                                    .ghost()
                                    .xsmall()
                                    .label(l.t("reset"))
                                    .accessibility_label(l.t("appearance-zoom-reset"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_ui_font_scale(1.0, cx);
                                    })),
                            ),
                    ),
            )
            .child(
                // Live mini transcript preview card
                v_flex()
                    .id("settings-typography-preview")
                    .role(AccessRole::Group)
                    .test_support()
                    .aria_label(l.t("appearance-preview-label"))
                    .m(px(14.))
                    .p(px(12.))
                    .gap(px(6.))
                    .rounded(px(6.))
                    .bg(p.background)
                    .border_1()
                    .border_color(p.border_subtle)
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(l.t("appearance-preview")),
                    )
                    .child(
                        div()
                            .text_size(px((prose_px * self.state.ui_font_scale).clamp(11.0, 24.0)))
                            .line_height(gpui_kit::relative(line_height))
                            .text_color(p.foreground)
                            .child(l.t("appearance-preview-text")),
                    )
                    .child(
                        div()
                            .px(px(8.))
                            .py(px(5.))
                            .rounded(px(4.))
                            .bg(p.muted)
                            .border_1()
                            .border_color(p.border)
                            .text_size(px((code_px * self.state.ui_font_scale).clamp(10.0, 22.0)))
                            .font_family(mono)
                            .text_color(p.foreground)
                            // Sample code reads the same in every language.
                            .child("let contrast = fg.contrast_ratio(bg); // >= 7.0 WCAG AAA"),
                    ),
            );

        let accessibility_card = v_flex()
            .id("settings-accessibility-card")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-a11y-label"))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .child(
                v_flex()
                    .p(px(14.))
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(l.t("appearance-a11y")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-a11y-desc")),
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
                                    .child(l.t("appearance-motion")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(l.t("appearance-motion-desc")),
                            ),
                    )
                    .child(
                        Switch::new("settings-reduced-motion-switch")
                            .small()
                            .checked(reduced_motion)
                            .accessibility_label(l.t("appearance-motion"))
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_reduced_motion(*checked, cx);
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
                                    .child(l.t("appearance-focus")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child(l.t("appearance-focus-desc")),
                            ),
                    )
                    .child(
                        Switch::new("settings-focus-rings-switch")
                            .small()
                            .checked(focus_rings)
                            .accessibility_label(l.t("appearance-focus"))
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_always_visible_focus_rings(*checked, cx);
                            })),
                    ),
            );

        v_flex()
            .id("settings-appearance-view")
            .role(AccessRole::Group)
            .test_support()
            .aria_label(l.t("appearance-label"))
            .w_full()
            .gap(px(20.))
            .child(settings_page_heading(
                l.t("settings-tab-appearance"),
                l.t("appearance-subtitle"),
                p,
            ))
            .child(self.render_match_system_card(p, cx))
            .child(
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(
                                l.t_with("appearance-builtin", &[("count", theme_count.into())]),
                            ),
                    )
                    .child(grid),
            )
            .when(!self.state.custom_themes.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.tertiary)
                                .child(l.t("appearance-imported")),
                        )
                        .child(custom_row),
                )
            })
            .child(
                v_flex()
                    .p(px(16.))
                    .gap(px(10.))
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .child(l.t("appearance-import")),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(l.t("appearance-import-desc")),
                    )
                    .child(
                        Textarea::new(self.zed_theme_input())
                            .aria_label(l.t("appearance-import-input")),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("apply-zed-theme-btn")
                                .primary()
                                .small()
                                .icon(IconName::Palette)
                                .label(l.t("appearance-import-apply"))
                                .disabled(self.zed_theme_import_task.is_some())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_pasted_zed_theme(cx);
                                })),
                        ),
                    ),
            )
            .child(typography_card)
            .child(accessibility_card)
    }
}
