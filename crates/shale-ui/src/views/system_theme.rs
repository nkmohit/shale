//! The "Match system" theme choice: one light and one dark theme that follow the system.

use crate::views::a11y::AccessRole;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Context, FontWeight, IntoElement, ParentElement as _, Styled as _, WindowAppearance, div,
    prelude::*, px,
};
use shale_core::{ShaleThemeTokens, ThemeAppearance};

use super::ShaleRootView;
use crate::theme::{
    ShalePalette, apply_shale_theme_with_typography, builtin_all_themes, shale_dark_tokens,
    shale_light_tokens, system_appearance_is_dark,
};

impl ShaleRootView {
    /// Records the appearance the system reports for this window and, while following the
    /// system, switches the theme. GPUI calls this for every open window, so each one keeps
    /// its own state right; the theme itself is shared by all of them.
    pub fn set_system_appearance(&mut self, appearance: WindowAppearance, cx: &mut Context<Self>) {
        self.state.system_is_dark = system_appearance_is_dark(appearance);
        if self.state.theme_follows_system {
            self.apply_system_theme(cx);
        }
    }

    /// Turns "Match system" on or off. Turning it off keeps the theme that is on screen.
    pub fn set_theme_follows_system(&mut self, follow: bool, cx: &mut Context<Self>) {
        self.state.theme_follows_system = follow;
        if follow {
            self.apply_system_theme(cx);
        }
        self.persist_preferences();
        cx.notify();
    }

    /// Applies a theme picked in Settings. While following the system it becomes the light or
    /// the dark theme of the pair, and shows once the system has that appearance.
    pub(super) fn choose_theme(&mut self, theme: ShaleThemeTokens, cx: &mut Context<Self>) {
        if !self.state.theme_follows_system {
            self.apply_named_theme(theme, cx);
            return;
        }
        match theme.appearance {
            ThemeAppearance::Light => self.state.system_light_theme = theme.name,
            ThemeAppearance::Dark => self.state.system_dark_theme = theme.name,
        }
        self.set_theme_follows_system(true, cx);
    }

    /// Whether Settings marks the theme `name` as chosen. `active_name` is the one on screen.
    pub(super) fn is_theme_chosen(&self, name: &str, active_name: &str) -> bool {
        if self.state.theme_follows_system {
            name == self.state.system_light_theme || name == self.state.system_dark_theme
        } else {
            name == active_name
        }
    }

    fn apply_system_theme(&mut self, cx: &mut Context<Self>) {
        self.state.sync_theme_with_system();
        let theme = builtin_all_themes()
            .into_iter()
            .chain(self.state.custom_themes.iter().cloned())
            .find(|theme| theme.name == self.state.active_theme_name)
            .unwrap_or_else(|| {
                if self.state.is_dark {
                    shale_dark_tokens()
                } else {
                    shale_light_tokens()
                }
            });
        apply_shale_theme_with_typography(
            &theme,
            self.state.ui_font_scale,
            self.state.prose_size_px,
            self.state.code_size_px,
            cx,
        );
        cx.notify();
    }

    pub(super) fn render_match_system_card(
        &self,
        p: ShalePalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let follows = self.state.theme_follows_system;
        let description = if follows {
            format!(
                "Light: {} · Dark: {}. Pick a light and a dark theme below to change them.",
                self.state.system_light_theme, self.state.system_dark_theme
            )
        } else {
            "Switch between a light and a dark theme with this computer.".to_owned()
        };
        h_flex()
            .id("settings-match-system-card")
            .test_support()
            .role(AccessRole::Group)
            .aria_label("Match system appearance")
            .p(px(14.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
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
                            .child("Match system"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted_foreground)
                            .child(description),
                    ),
            )
            .child(
                Switch::new("settings-match-system-switch")
                    .accessibility_label("Match system appearance")
                    .small()
                    .checked(follows)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.set_theme_follows_system(*checked, cx);
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui_kit::component::{ActiveTheme as _, Root};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Entity, TestAppContext, WindowHandle, size};
    use shale_core::{AppCommand, AppPreferences, CoreEvent};

    use super::*;
    use crate::{AppMode, SettingsTab, ShaleUiState};

    type SavedPreferences = Arc<Mutex<Vec<AppPreferences>>>;

    /// Opens a window in Settings, Appearance. Test windows report a light appearance.
    fn mount(
        cx: &mut TestAppContext,
        preferences: &AppPreferences,
    ) -> (WindowHandle<Root>, Entity<ShaleRootView>, SavedPreferences) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::register_keybindings(cx);
        });
        let mut state = ShaleUiState::default();
        state.mode = AppMode::Settings;
        state.settings_tab = SettingsTab::Appearance;
        state.load_theme_choice(preferences);
        let saved = SavedPreferences::default();
        let sink = Arc::clone(&saved);
        let mut content = None;
        let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
            let on_command = Arc::new(move |command| {
                if let AppCommand::SavePreferences { preferences, .. } = command {
                    sink.lock().unwrap().push(preferences);
                }
            });
            let view = cx.new(|cx| ShaleRootView::with_state(state, on_command, window, cx));
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        (handle, content.expect("root view"), saved)
    }

    fn active_theme(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> String {
        view.read(cx).state().active_theme_name.clone()
    }

    #[test]
    fn every_window_appearance_maps_to_light_or_dark() {
        assert!(system_appearance_is_dark(WindowAppearance::Dark));
        assert!(system_appearance_is_dark(WindowAppearance::VibrantDark));
        assert!(!system_appearance_is_dark(WindowAppearance::Light));
        assert!(!system_appearance_is_dark(WindowAppearance::VibrantLight));
    }

    #[gpui_kit::test]
    fn all_windows_of_a_new_profile_follow_the_system(cx: &mut TestAppContext) {
        let preferences = AppPreferences::for_new_profile();
        let (_, first, _) = mount(cx, &preferences);
        let (_, second, _) = mount(cx, &preferences);
        cx.update(|cx| {
            assert!(!cx.theme().is_dark());
            // GPUI tells each window about the change.
            for view in [&first, &second] {
                view.update(cx, |view, cx| {
                    view.set_system_appearance(WindowAppearance::Dark, cx);
                });
            }
            assert!(cx.theme().is_dark());
            for view in [&first, &second] {
                assert_eq!(active_theme(view, cx), "Shale Dark");
                assert!(view.read(cx).state().is_dark);
            }
        });
    }

    #[gpui_kit::test]
    fn the_first_frame_uses_what_the_system_reported_at_startup(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut state = ShaleUiState::default();
        state.reported_system_is_dark = Some(true);
        state.load_theme_choice(&AppPreferences::for_new_profile());
        let mut content = None;
        // The window itself still reports light, as on Linux before the portal answers.
        cx.open_window(size(px(1440.), px(900.)), |window, cx| {
            assert!(!system_appearance_is_dark(window.appearance()));
            let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
            content = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = content.expect("root view");
        cx.update(|cx| {
            assert!(cx.theme().is_dark());
            assert_eq!(active_theme(&view, cx), "Shale Dark");
        });
        // A change that comes later is followed.
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.set_system_appearance(WindowAppearance::Light, cx);
            });
            assert!(!cx.theme().is_dark());
        });
    }

    #[gpui_kit::test]
    fn a_chosen_theme_ignores_the_system(cx: &mut TestAppContext) {
        let preferences = AppPreferences {
            active_theme_name: "Gruvbox Dark".into(),
            ..AppPreferences::default()
        };
        let (_, view, saved) = mount(cx, &preferences);
        cx.update(|cx| {
            for appearance in [WindowAppearance::Dark, WindowAppearance::Light] {
                view.update(cx, |view, cx| view.set_system_appearance(appearance, cx));
                assert_eq!(active_theme(&view, cx), "Gruvbox Dark");
                assert!(cx.theme().is_dark());
            }
        });
        assert!(saved.lock().unwrap().is_empty());
    }

    #[gpui_kit::test]
    fn the_pair_is_chosen_in_settings_and_survives_a_restart(cx: &mut TestAppContext) {
        let (window, view, saved) = mount(cx, &AppPreferences::default());
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(active_theme(&view, cx), "Shale Dark");
            window.click("settings-match-system-switch", cx);
            assert_eq!(active_theme(&view, cx), "Shale Light");

            // A light theme shows at once, a dark one when the system turns dark.
            window.click("theme-tile-rose-pine-dawn", cx);
            window.click("theme-tile-tokyo-night", cx);
            assert_eq!(active_theme(&view, cx), "Rosé Pine Dawn");
            assert!(!cx.theme().is_dark());
            view.update(cx, |view, cx| {
                view.set_system_appearance(WindowAppearance::Dark, cx);
            });
            assert_eq!(active_theme(&view, cx), "Tokyo Night");
        })
        .unwrap();

        let preferences = saved.lock().unwrap().last().cloned().expect("saved");
        assert!(preferences.theme_follows_system);
        let (window, restarted, _) = mount(cx, &AppPreferences::default());
        cx.update_window(window.into(), |_, window, cx| {
            restarted.update(cx, |view, cx| {
                view.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
            });
            assert_eq!(active_theme(&restarted, cx), "Rosé Pine Dawn");
            assert!(!cx.theme().is_dark());

            // The theme button chooses one theme, which ends following.
            window.render_frame(cx);
            window.click("toggle-theme", cx);
            restarted.update(cx, |view, cx| {
                view.set_system_appearance(WindowAppearance::Light, cx);
            });
            assert_eq!(active_theme(&restarted, cx), "Shale Dark");
            assert!(!restarted.read(cx).state().theme_follows_system);
        })
        .unwrap();
    }
}
