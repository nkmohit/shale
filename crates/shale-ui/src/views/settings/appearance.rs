//! Settings → Appearance tab (6-theme gallery, Zed theme JSON import, typography, and accessibility).

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div, prelude::*, px,
};
use shale_core::{AppCommand, NotificationLevel, ThemeAppearance};

use crate::theme::{
    ShalePalette, apply_zed_theme_json, builtin_all_themes, platform_shortcut,
    tabular_mono_features,
};
use crate::views::ShaleRootView;

use super::{settings_page_heading, theme_preview_tile, theme_tile_id};

impl ShaleRootView {
    pub(super) fn render_settings_appearance(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let active_name = self.state.active_theme_name.clone();
        let custom_themes = self.state.custom_themes.clone();
        let vw: f32 = window.viewport_size().width.into();
        let cols_per_row = if vw < 1160.0 { 2 } else { 4 };

        let all_themes = builtin_all_themes();
        let mut grid = v_flex().w_full().gap(px(12.));
        for chunk in all_themes.chunks(cols_per_row) {
            let mut row = h_flex().w_full().gap(px(12.)).items_stretch();
            for tokens in chunk {
                let tile_id = theme_tile_id(&tokens.name);
                let selected = active_name == tokens.name;
                let tokens_clone = tokens.clone();
                let tile_label = format!("Theme {}", tokens.name);
                row = row.child(
                    theme_preview_tile(tile_id, tokens, selected, p)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.apply_named_theme(tokens_clone.clone(), cx);
                        }))
                        .test_support()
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

        let mut custom_row = h_flex().gap(px(10.)).flex_wrap();
        for theme in custom_themes {
            let name = theme.name.clone();
            let selected = active_name == name;
            let theme_clone = theme;
            custom_row = custom_row.child(
                div()
                    .id(SharedString::from(format!("custom-theme-pill-{name}")))
                    .cursor_pointer()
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
                        this.apply_named_theme(theme_clone.clone(), cx);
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
            .test_support()
            .aria_label("Typography and reading")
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
                            .child("Typography & Reading"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Fine-tune prose size, code block size, line height, and interface zoom live."),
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
                            .child("Prose size (12–20 px)"),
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
                                    .accessibility_label("Decrease prose size")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_prose_size_px(this.state.prose_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("prose-size-val")
                                    .test_support()
                                    .aria_label(format!("Prose size {:.0}px", prose_px))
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
                                    .accessibility_label("Increase prose size")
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
                            .child("Code size (11–18 px)"),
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
                                    .accessibility_label("Decrease code size")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_code_size_px(this.state.code_size_px - 1.0, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("code-size-val")
                                    .test_support()
                                    .aria_label(format!("Code size {:.0}px", code_px))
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
                                    .accessibility_label("Increase code size")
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
                            .child("Line height (1.30–1.90)"),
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
                                    .accessibility_label("Decrease line height")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_line_height(this.state.line_height - 0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("line-height-val")
                                    .test_support()
                                    .aria_label(format!("Line height {:.2}", line_height))
                                    .w(px(44.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{:.2}", line_height)),
                            )
                            .child(
                                Button::new("line-height-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label("Increase line height")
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
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.foreground)
                            .child(format!(
                                "UI Zoom ({} / {} / {})",
                                platform_shortcut("⌘=", "Ctrl+="),
                                platform_shortcut("⌘-", "Ctrl+-"),
                                platform_shortcut("⌘0", "Ctrl+0"),
                            )),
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
                                    .accessibility_label("Zoom out")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(-0.05, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("ui-zoom-val")
                                    .test_support()
                                    .aria_label(format!("UI zoom {zoom_pct}%"))
                                    .w(px(46.))
                                    .text_center()
                                    .text_size(px(11.5))
                                    .font_family(mono.clone())
                                    .font_features(tabular_mono_features())
                                    .text_color(p.foreground)
                                    .child(format!("{zoom_pct}%")),
                            )
                            .child(
                                Button::new("ui-zoom-inc")
                                    .outline()
                                    .xsmall()
                                    .label("+")
                                    .accessibility_label("Zoom in")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.step_ui_font_scale(0.05, cx);
                                    })),
                            )
                            .child(
                                Button::new("ui-zoom-reset")
                                    .ghost()
                                    .xsmall()
                                    .label("Reset")
                                    .accessibility_label("Reset zoom")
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
                    .test_support()
                    .aria_label("Live typography preview")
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
                            .child("LIVE PREVIEW"),
                    )
                    .child(
                        div()
                            .text_size(px((prose_px * self.state.ui_font_scale).clamp(11.0, 24.0)))
                            .line_height(gpui_kit::relative(line_height))
                            .text_color(p.foreground)
                            .child("Native desktop typography scales smoothly across prose, headings, and inline code."),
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
                            .child("let contrast = fg.contrast_ratio(bg); // >= 7.0 WCAG AAA"),
                    ),
            );

        let accessibility_card = v_flex()
            .id("settings-accessibility-card")
            .test_support()
            .aria_label("Accessibility settings")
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
                            .child("Accessibility"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child("Motion comfort and high-visibility keyboard focus indicators."),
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
                                    .child("Reduced Motion"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Disable streaming text fade, sparkline animation, and panel spring travel."),
                            ),
                    )
                    .child(
                        Switch::new("settings-reduced-motion-switch")
                            .small()
                            .checked(reduced_motion)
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
                                    .child("Always-Visible Focus Rings"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted_foreground)
                                    .child("Render crisp 2px high-contrast focus outlines across keyboard-navigated controls."),
                            ),
                    )
                    .child(
                        Switch::new("settings-focus-rings-switch")
                            .small()
                            .checked(focus_rings)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.set_always_visible_focus_rings(*checked, cx);
                            })),
                    ),
            );

        v_flex()
            .id("settings-appearance-view")
            .test_support()
            .aria_label("Appearance and themes")
            .w_full()
            .gap(px(20.))
            .child(settings_page_heading(
                "Appearance",
                "Built-in dark, light, and WCAG AAA high-contrast palettes, typography controls, and live Zed theme JSON import.",
                p,
            ))
            .child(
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.tertiary)
                            .child(format!("BUILT-IN THEMES ({theme_count})")),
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
                                .child("IMPORTED ZED THEMES"),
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
                            .child("Import Zed Theme JSON"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(
                                "Paste any standard Zed theme JSON document to preview and apply it live.",
                            ),
                    )
                    .child(
                        Textarea::new(&self.zed_theme_input)
                            .aria_label("Zed theme JSON"),
                    )
                    .child(
                        h_flex().justify_end().child(
                            Button::new("apply-zed-theme-btn")
                                .primary()
                                .small()
                                .icon(IconName::Palette)
                                .label("Apply Zed Theme")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let raw = this.zed_theme_input.read(cx).value().to_string();
                                    match apply_zed_theme_json(&raw, cx) {
                                        Ok(themes) => {
                                            if let Some(first) = themes.first() {
                                                this.state.is_dark =
                                                    first.appearance == ThemeAppearance::Dark;
                                                this.state.active_theme_name = first.name.clone();
                                                crate::theme::apply_ui_font_scale(
                                                    this.state.ui_font_scale,
                                                    cx,
                                                );
                                            }
                                            for t in themes {
                                                if let Some(slot) = this
                                                    .state
                                                    .custom_themes
                                                    .iter_mut()
                                                    .find(|e| e.name == t.name)
                                                {
                                                    *slot = t;
                                                } else {
                                                    this.state.custom_themes.push(t);
                                                }
                                            }
                                            this.emit_command(AppCommand::ImportZedTheme {
                                                json: raw,
                                            });
                                            this.persist_preferences();
                                            this.state.push_notification(
                                                NotificationLevel::Success,
                                                "Theme applied",
                                                format!(
                                                    "Active theme: {}",
                                                    this.state.active_theme_name
                                                ),
                                            );
                                        }
                                        Err(err) => {
                                            this.state.push_notification(
                                                NotificationLevel::Error,
                                                "Invalid Zed theme",
                                                err.to_string(),
                                            );
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .child(typography_card)
            .child(accessibility_card)
    }
}
