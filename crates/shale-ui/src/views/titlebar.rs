//! Top 34px hairline title bar with the Shale brand, navigation toggles, 2-mode Chat/Arena switcher, and compact utility actions.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, IconName, Sizable as _, TitleBar, h_flex};
use gpui_kit::{
    Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div, prelude::*, px,
};

use crate::i18n::Translate as _;
use crate::state::AppMode;
use crate::theme::{
    ShaleFocusRingExt as _, ShalePalette, UiFontScale, shale_strata_mark, tabular_mono_features,
    text_tooltip,
};
use crate::views::a11y::{AccessRole, AccessibleElementExt as _, Orientation};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

/// Viewport width below which the title bar switches to compact button widths.
const COMPACT_TITLEBAR_WIDTH: f32 = 1100.0;
/// Viewport width below which secondary title bar items (perf chip, shortcuts icon) hide.
pub(crate) const ULTRA_COMPACT_TITLEBAR_WIDTH: f32 = 980.0;
/// Default macOS leading padding applied by `gpui-kit`'s `TitleBar` (`TITLE_BAR_LEFT_PADDING`).
const GPUI_KIT_MACOS_TITLEBAR_LEFT_PADDING: f32 = 80.0;
/// Default non-macOS leading padding applied by `gpui-kit`'s `TitleBar` (`TITLE_BAR_LEFT_PADDING`).
const GPUI_KIT_NON_MACOS_TITLEBAR_LEFT_PADDING: f32 = 12.0;
/// Leading inset (in logical pixels) reserved on macOS so both the native
/// traffic lights (`x ≈ 9..67px`) and the purple single-window sharing
/// indicator (`~66px` wide, reaching `x ≈ 72..79px` plus visual halo) stay
/// cleanly clear of the sidebar toggle and the Shale wordmark in windowed and
/// fullscreen modes.
pub const MACOS_TRAFFIC_LIGHTS_INSET: f32 = 96.0;
/// Tallest mode switcher that leaves clearance inside the fixed `34px` title bar.
const MAX_TITLEBAR_SWITCHER_HEIGHT: f32 = 30.0;
/// Tallest mode segment or chip that fits inside [`MAX_TITLEBAR_SWITCHER_HEIGHT`].
const MAX_TITLEBAR_SEGMENT_HEIGHT: f32 = 26.0;
/// Trailing horizontal padding for the custom title bar across all platforms.
/// Matches `gpui-kit`'s non-macOS leading padding (`12px`) so Linux and Windows
/// title bars remain horizontally balanced.
const TITLEBAR_RIGHT_PADDING: f32 = 12.0;

/// Computes the optional explicit left padding override passed to `gpui-kit`'s [`TitleBar`].
///
/// - On **macOS**, returns `Some(inset)` reserving at least [`MACOS_TRAFFIC_LIGHTS_INSET`]
///   (or `gpui-kit`'s `80px + 0.75rem` fullscreen inset when scaled typography makes that larger)
///   so native traffic lights and the purple window-sharing indicator never obscure the sidebar
///   toggle or Shale wordmark across windowed and fullscreen transitions.
/// - On **Linux and Windows**, returns `None` so `gpui-kit`'s built-in `TITLE_BAR_LEFT_PADDING`
///   (`12px`) and fullscreen inset (`+0.75rem`) are preserved intact instead of being overwritten.
pub fn titlebar_left_inset_override(
    is_macos: bool,
    is_fullscreen: bool,
    rem_size_px: f32,
) -> Option<f32> {
    if !is_macos {
        return None;
    }
    let fullscreen_inset = if is_fullscreen {
        0.75 * rem_size_px
    } else {
        0.0
    };
    Some(MACOS_TRAFFIC_LIGHTS_INSET.max(GPUI_KIT_MACOS_TITLEBAR_LEFT_PADDING + fullscreen_inset))
}

/// Returns the effective leading inset (in logical pixels) before the first
/// title-bar control (`toggle-sidebar`) for the given platform, fullscreen
/// state, and root rem size.
pub fn effective_titlebar_left_inset(is_macos: bool, is_fullscreen: bool, rem_size_px: f32) -> f32 {
    if let Some(override_px) = titlebar_left_inset_override(is_macos, is_fullscreen, rem_size_px) {
        override_px
    } else {
        let fullscreen_inset = if is_fullscreen {
            0.75 * rem_size_px
        } else {
            0.0
        };
        GPUI_KIT_NON_MACOS_TITLEBAR_LEFT_PADDING + fullscreen_inset
    }
}

impl ShaleRootView {
    pub(crate) fn render_titlebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.render_titlebar_for_platform(cfg!(target_os = "macos"), window, cx)
    }

    pub(crate) fn render_titlebar_for_platform(
        &self,
        is_macos: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = ShalePalette::from_app(cx);
        let l = self.state.language;
        let mono = cx.theme().mono_font_family.clone();
        let ui = UiFontScale::from_app(cx);
        let vw = ui.effective_width(window.viewport_size().width.into());
        // The bar height is fixed because the native window buttons are, so boxes inside it stop
        // growing before they reach its edges. The largest label still fits.
        let segment_h = ui.px(22.).min(px(MAX_TITLEBAR_SEGMENT_HEIGHT));
        let switcher_h = ui.px(26.).min(px(MAX_TITLEBAR_SWITCHER_HEIGHT));
        let compact_bar = vw < COMPACT_TITLEBAR_WIDTH;
        let ultra_compact = vw < ULTRA_COMPACT_TITLEBAR_WIDTH;

        let active_mode = self.state.mode;
        let arena_mark = self.state.arena_mark();
        let title = match &self.state.active_tree {
            Some(_) => self.state.active_conversation_title().to_owned().into(),
            None => l.t("new-chat"),
        };
        let sidebar_collapsed = self.state.sidebar_collapsed;
        let inspector_collapsed = self.effective_inspector_collapsed(window);
        let show_perf = self.state.show_perf_chip && !ultra_compact;
        let perf = self.state.perf;
        let is_dark = self.state.is_dark;

        let mode_btn = |mode: AppMode,
                        id: &'static str,
                        window: &mut Window,
                        cx: &mut Context<Self>| {
            let selected = active_mode == mode;
            let mark = arena_mark.filter(|_| mode == AppMode::Arena);
            let mark_id = "titlebar-arena-activity";
            let btn_focus = keyed_focus_handle(
                gpui_kit::SharedString::from(format!("focus-titlebar-{id}")),
                window,
                cx,
            );
            div()
                .id(id)
                .role(AccessRole::Tab)
                .aria_selected(selected)
                .test_support()
                .aria_label(match mark {
                    Some(mark) => format!("{}, {}", l.t(mode.message_key()), mark.arena_label()),
                    None => l.t(mode.message_key()).to_string(),
                })
                .track_focus(&btn_focus)
                .tab_index(0)
                .tab_stop(true)
                .cursor_pointer()
                .h(segment_h)
                .min_w(ui.px(if compact_bar { 56. } else { 72. }))
                .px(px(if compact_bar { 8. } else { 10. }))
                .rounded(px(5.))
                .border_1()
                .border_color(if selected {
                    p.input_border
                } else {
                    gpui_kit::transparent_black()
                })
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(ui.px(12.))
                .when(selected, |this| {
                    this.bg(p.background)
                        .text_color(p.foreground)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!selected, |this| {
                    this.text_color(p.muted_foreground)
                        .hover(|s| s.text_color(p.foreground))
                })
                .shale_focus_ring(p)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_mode(mode, window, cx);
                }))
                .gap(px(4.))
                .child(l.t(mode.message_key()))
                .children(mark.map(|m| m.render(mark_id, m.arena_label(), p)))
        };

        let left_cluster = h_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap(px(8.))
            .items_center()
            .child(
                Button::new("toggle-sidebar")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(if sidebar_collapsed {
                        IconName::PanelLeftOpen
                    } else {
                        IconName::PanelLeft
                    })
                    .accessibility_label(l.t("titlebar-toggle-sidebar"))
                    .tooltip(l.t("titlebar-toggle-sidebar"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.sidebar_collapsed = !this.state.sidebar_collapsed;
                        this.persist_preferences();
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .id("titlebar-brand")
                    .test_support()
                    .a11y_static_text("Shale")
                    .gap(px(8.))
                    .items_center()
                    .flex_shrink_0()
                    .child(shale_strata_mark(14., p.primary, p.muted_foreground))
                    .child(
                        div()
                            .text_size(ui.px(13.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.foreground)
                            .whitespace_nowrap()
                            .child("Shale"),
                    ),
            )
            .child(
                div()
                    .id("titlebar-conv-title")
                    .a11y_static_text(title.clone())
                    .test_support()
                    // The bar never shrinks below the natural width of its content, and there the
                    // `0%` basis of `flex_1` counts as the full title. A basis in pixels keeps a
                    // long title from pushing the buttons out of the window.
                    .flex_1()
                    .flex_basis(px(0.))
                    .min_w_0()
                    .truncate()
                    .tooltip(text_tooltip(title.clone()))
                    .text_size(ui.px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(p.muted_foreground)
                    .child(title),
            );

        let center_switcher = h_flex()
            .id("mode-switcher")
            .role(AccessRole::TabList)
            .aria_orientation(Orientation::Horizontal)
            .test_support()
            .aria_label(l.t("titlebar-mode-switcher"))
            .h(switcher_h)
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(p.elevated)
            .border_1()
            .border_color(p.border_subtle)
            .items_center()
            .flex_shrink_0()
            .child(mode_btn(AppMode::Chat, "mode-chat", window, cx))
            .child(mode_btn(AppMode::Arena, "mode-arena", window, cx));
        let microphone_indicator = self.render_microphone_indicator(compact_bar, cx);

        let right_cluster = h_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .justify_end()
            .gap(px(6.))
            .items_center()
            .when(show_perf, |this| {
                this.child(
                    div()
                        .id("titlebar-perf-chip")
                        .test_support()
                        .a11y_static_text(perf.summary_label())
                        .h(segment_h)
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.background.opacity(0.45))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(ui.px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .font_family(mono.clone())
                        .font_features(tabular_mono_features())
                        .text_color(p.muted_foreground)
                        .child(perf.rss_label())
                        .child(div().text_color(p.border).child("·"))
                        .child(perf.fps_label()),
                )
            })
            .child(
                Button::new("titlebar-quick-ask")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(IconName::SquareTerminal)
                    .accessibility_label(l.t("titlebar-open-quick-ask"))
                    .tooltip(l.t_with(
                        "name-with-hint",
                        &[
                            ("name", l.t("titlebar-quick-ask").as_ref().into()),
                            ("hint", self.state.quick_ask_shortcut_label().into()),
                        ],
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_quick_ask(window, cx);
                    })),
            )
            .when(!ultra_compact, |this| {
                this.child(
                    Button::new("toggle-shortcuts")
                        .ghost()
                        .xsmall()
                        .min_w(MIN_POINTER_TARGET)
                        .min_h(MIN_POINTER_TARGET)
                        .icon(IconName::Info)
                        .accessibility_label(l.t("titlebar-shortcuts"))
                        .tooltip(l.t("titlebar-shortcuts"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_keyboard_cheatsheet(window, cx);
                        })),
                )
            })
            .child(
                Button::new("toggle-theme")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(if is_dark {
                        IconName::Sun
                    } else {
                        IconName::Moon
                    })
                    .accessibility_label(l.t("titlebar-toggle-theme"))
                    .tooltip(
                        match crate::actions::live_shortcut_label(cx, &crate::actions::ToggleTheme)
                        {
                            Some(hint) => l.t_with(
                                "name-with-hint",
                                &[
                                    ("name", l.t("titlebar-toggle-theme-tip").as_ref().into()),
                                    ("hint", hint.into()),
                                ],
                            ),
                            None => l.t("titlebar-toggle-theme-tip"),
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next_dark = !this.state.is_dark;
                        this.set_theme_dark(next_dark, cx);
                    })),
            )
            .child(
                Button::new("toggle-inspector")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(if inspector_collapsed {
                        IconName::PanelRightOpen
                    } else {
                        IconName::PanelRight
                    })
                    .accessibility_label(l.t("titlebar-toggle-inspector"))
                    .tooltip(l.t("titlebar-toggle-inspector"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_inspector(window, cx);
                    })),
            )
            .child(
                Button::new("titlebar-settings")
                    .ghost()
                    .xsmall()
                    .min_w(MIN_POINTER_TARGET)
                    .min_h(MIN_POINTER_TARGET)
                    .icon(IconName::Settings)
                    .accessibility_label(l.t("titlebar-open-settings"))
                    .tooltip(
                        match crate::actions::live_shortcut_label(cx, &crate::actions::OpenSettings)
                        {
                            Some(hint) => l.t_with(
                                "name-with-hint",
                                &[
                                    ("name", l.t("mode-settings").as_ref().into()),
                                    ("hint", hint.into()),
                                ],
                            ),
                            None => l.t("mode-settings"),
                        },
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        let next = if this.state.mode == AppMode::Settings {
                            AppMode::Chat
                        } else {
                            AppMode::Settings
                        };
                        this.set_mode(next, window, cx);
                    })),
            );

        let rem_size_px: f32 = window.rem_size().into();
        let left_inset_override =
            titlebar_left_inset_override(is_macos, window.is_fullscreen(), rem_size_px);

        TitleBar::new()
            .window_controls(false)
            .bg(p.surface)
            .border_color(p.border)
            .when_some(left_inset_override, |this, inset| this.pl(px(inset)))
            .pr(px(TITLEBAR_RIGHT_PADDING))
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(if compact_bar { 8. } else { 12. }))
                    .child(left_cluster)
                    .child(center_switcher)
                    // Never shrinks or clips, unlike the clusters beside it.
                    .children(
                        microphone_indicator
                            .map(|indicator| div().flex_shrink_0().child(indicator)),
                    )
                    .child(right_cluster),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::base::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, Render, TestAppContext, size};

    use super::*;
    use crate::state::demo_showcase_state;

    #[test]
    fn macos_inset_clears_traffic_lights_and_window_sharing_indicator() {
        let traffic_light_x: f32 = TitleBar::title_bar_options()
            .traffic_light_position
            .expect("TitleBar sets macOS traffic_light_position")
            .x
            .into();
        // macOS 26 traffic lights (~58px) and the native purple single-window
        // sharing indicator (~66px, anchored up to ~13px from the left edge)
        // extend to roughly 79px. Reserve comfortable breathing room past both.
        let sharing_indicator_right_edge = traffic_light_x.max(13.0) + 66.0;

        let windowed = titlebar_left_inset_override(true, false, 16.0)
            .expect("macOS must reserve explicit leading clearance");
        assert_eq!(windowed, MACOS_TRAFFIC_LIGHTS_INSET);
        assert!(
            windowed > GPUI_KIT_MACOS_TITLEBAR_LEFT_PADDING,
            "macOS inset ({windowed}px) must exceed gpui-kit's bare 80px default to clear the sharing indicator"
        );
        assert!(
            windowed >= sharing_indicator_right_edge + 12.0,
            "macOS inset ({windowed}px) must leave breathing room past sharing indicator right edge ({sharing_indicator_right_edge}px)"
        );

        // Fullscreen at default 16px rem keeps the same clearance with no horizontal jump.
        let fullscreen_default_rem = titlebar_left_inset_override(true, true, 16.0)
            .expect("macOS fullscreen must keep leading clearance");
        assert_eq!(fullscreen_default_rem, MACOS_TRAFFIC_LIGHTS_INSET);

        // Scaled typography (24px rem -> 18px fullscreen inset) honors gpui-kit's larger inset.
        let fullscreen_large_rem = titlebar_left_inset_override(true, true, 24.0)
            .expect("macOS fullscreen with scaled rem");
        assert_eq!(fullscreen_large_rem, 98.0);
    }

    #[test]
    fn non_macos_preserves_gpui_kit_default_and_fullscreen_insets() {
        assert_eq!(titlebar_left_inset_override(false, false, 16.0), None);
        assert_eq!(titlebar_left_inset_override(false, true, 16.0), None);
        assert_eq!(effective_titlebar_left_inset(false, false, 16.0), 12.0);
        assert_eq!(effective_titlebar_left_inset(false, true, 16.0), 24.0);
    }

    struct PlatformTitlebarHarness {
        root: Entity<ShaleRootView>,
        is_macos: bool,
    }

    impl Render for PlatformTitlebarHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.root.update(cx, |root, cx| {
                root.render_titlebar_for_platform(self.is_macos, window, cx)
                    .into_any_element()
            })
        }
    }

    #[gpui_kit::test]
    fn rendered_macos_titlebar_clears_traffic_lights_at_standard_and_compact_widths(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);

        for (vw, vh) in [(1440.0_f32, 900.0_f32), (1024.0, 700.0), (900.0, 600.0)] {
            let mut root_entity = None;
            let handle = cx.open_window(size(px(vw), px(vh)), |window, cx| {
                let root = cx.new(|cx| {
                    ShaleRootView::with_state(demo_showcase_state(), Arc::new(|_| {}), window, cx)
                });
                root_entity = Some(root.clone());
                let harness = cx.new(|_| PlatformTitlebarHarness {
                    root,
                    is_macos: true,
                });
                Root::new(harness, window, cx)
            });
            let root = root_entity.expect("root entity mounted");

            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);

                let toggle = window.find("toggle-sidebar");
                let brand = window.find("titlebar-brand");
                let switcher = window.find("mode-switcher");
                let settings = window.find("titlebar-settings");

                let toggle_left: f32 = toggle.bounds().left().into();
                let toggle_right: f32 = toggle.bounds().right().into();
                let brand_left: f32 = brand.bounds().left().into();
                let brand_right: f32 = brand.bounds().right().into();
                let switcher_left: f32 = switcher.bounds().left().into();
                let settings_right: f32 = settings.bounds().right().into();

                assert!(
                    (toggle_left - MACOS_TRAFFIC_LIGHTS_INSET).abs() < 0.5,
                    "viewport {vw}x{vh}: macOS toggle-sidebar left ({toggle_left}) must match MACOS_TRAFFIC_LIGHTS_INSET ({MACOS_TRAFFIC_LIGHTS_INSET})"
                );
                assert!(
                    brand_left >= toggle_right - 0.5,
                    "viewport {vw}x{vh}: Shale brand ({brand_left}) must sit clear of toggle-sidebar ({toggle_right})"
                );
                assert!(
                    brand_right - brand_left > 40.0,
                    "viewport {vw}x{vh}: Shale brand wordmark must remain fully rendered (width {})",
                    brand_right - brand_left
                );
                assert!(
                    brand_right <= switcher_left + 0.5,
                    "viewport {vw}x{vh}: Shale brand ({brand_right}) must not collide with mode switcher ({switcher_left})"
                );
                assert!(
                    settings_right <= vw - TITLEBAR_RIGHT_PADDING + 0.5,
                    "viewport {vw}x{vh}: right cluster ({settings_right}) must stay inside titlebar right padding"
                );

                // Sidebar toggle must remain interactive at its cleared macOS position.
                assert!(!root.read(cx).state().sidebar_collapsed);
                window.click("toggle-sidebar", cx);
                window.render_frame(cx);
                assert!(root.read(cx).state().sidebar_collapsed);

                // Fullscreen transition must maintain at least MACOS_TRAFFIC_LIGHTS_INSET clearance.
                window.toggle_fullscreen();
                window.refresh();
                window.render_frame(cx);
                let fs_toggle_left: f32 = window.find("toggle-sidebar").bounds().left().into();
                assert!(
                    fs_toggle_left >= MACOS_TRAFFIC_LIGHTS_INSET - 0.5,
                    "viewport {vw}x{vh}: macOS fullscreen toggle-sidebar left ({fs_toggle_left}) must stay >= {MACOS_TRAFFIC_LIGHTS_INSET}"
                );
                window.click("toggle-sidebar", cx);
                window.render_frame(cx);
                assert!(!root.read(cx).state().sidebar_collapsed);
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn rendered_non_macos_titlebar_keeps_compact_leading_padding(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
            let root = cx.new(|cx| {
                ShaleRootView::with_state(demo_showcase_state(), Arc::new(|_| {}), window, cx)
            });
            let harness = cx.new(|_| PlatformTitlebarHarness {
                root,
                is_macos: false,
            });
            Root::new(harness, window, cx)
        });

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);

            let rem_px: f32 = window.rem_size().into();
            let toggle_left: f32 = window.find("toggle-sidebar").bounds().left().into();
            let brand_left: f32 = window.find("titlebar-brand").bounds().left().into();
            let brand_right: f32 = window.find("titlebar-brand").bounds().right().into();
            let switcher_left: f32 = window.find("mode-switcher").bounds().left().into();

            #[cfg(not(target_os = "macos"))]
            assert!(
                (toggle_left - GPUI_KIT_NON_MACOS_TITLEBAR_LEFT_PADDING).abs() < 0.5,
                "non-macOS toggle-sidebar left ({toggle_left}) should keep gpui-kit's 12px default"
            );
            assert!(brand_left > toggle_left);
            assert!(brand_right <= switcher_left + 0.5);

            // Fullscreen adds gpui-kit's 0.75rem inset instead of being clobbered.
            window.toggle_fullscreen();
            window.refresh();
            window.render_frame(cx);
            let fs_toggle_left: f32 = window.find("toggle-sidebar").bounds().left().into();
            assert!(
                (fs_toggle_left - (toggle_left + 0.75 * rem_px)).abs() < 0.5,
                "non-macOS fullscreen toggle-sidebar left ({fs_toggle_left}) should add 0.75rem ({}) over windowed ({toggle_left})",
                0.75 * rem_px
            );
        })
        .unwrap();
    }
}
