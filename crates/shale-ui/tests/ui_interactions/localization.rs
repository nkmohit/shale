use super::helpers::*;
use super::*;

use gpui_kit::base::LayoutDirection;
use shale_core::{AppPreferences, LanguagePreference, UiLocale};
use shale_ui::i18n::Translate as _;

fn localized_state(locale: UiLocale) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.system_locale = locale;
    state
}

fn composer_placeholder(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> String {
    let composer = view.read(cx).composer_input().read(cx);
    composer.presentation().placeholder().to_string()
}

#[gpui_kit::test]
fn system_locale_is_displayed_until_a_language_is_chosen(cx: &mut TestAppContext) {
    let mut state = localized_state(UiLocale::De);
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let nav = |window: &mut gpui_kit::Window| {
            window
                .find("settings-nav-Appearance")
                .label()
                .expect("nav entry has a label")
                .to_string()
        };
        assert_eq!(nav(window), "Darstellung");
        assert_eq!(
            composer_placeholder(&view, cx),
            "Stell eine beliebige Frage"
        );

        window.click("language-es", cx);
        window.render_frame(cx);
        assert_eq!(nav(window), "Apariencia");
        assert_eq!(composer_placeholder(&view, cx), "Pregunta lo que quieras");
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SavePreferences { preferences }
                    if preferences.language == LanguagePreference::Fixed(UiLocale::Es)
            )),
            "choosing a language must persist it"
        );

        window.click("language-system", cx);
        window.render_frame(cx);
        assert_eq!(nav(window), "Darstellung");
    })
    .unwrap();
}

#[gpui_kit::test]
fn saved_language_is_applied_when_preferences_load(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, localized_state(UiLocale::En));

    cx.update_window(handle.into(), |_, window, cx| {
        // An Arabic system would make gpui-kit mirror its components although no
        // right-to-left catalog is displayed.
        LayoutDirection::Rtl.set_global(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: AppPreferences {
                        language: LanguagePreference::Fixed(UiLocale::ZhCn),
                        ..AppPreferences::default()
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().ui_locale(), UiLocale::ZhCn);
        assert_eq!(window.find("shale-sidebar").label(), Some("对话侧边栏"));
        assert_eq!(composer_placeholder(&view, cx), "随便问点什么");
        assert_eq!(LayoutDirection::global(cx), LayoutDirection::Ltr);
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SavePreferences { .. })),
            "loading preferences must not save them again"
        );
    })
    .unwrap();
}

/// Translated labels differ a lot in length, so the controls that must stay
/// reachable are measured in every language at the compact breakpoint.
#[gpui_kit::test]
fn every_locale_fits_the_1024x700_compact_layout(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    for &locale in UiLocale::ALL {
        for (mode, tab, ids) in [
            (
                AppMode::Chat,
                SettingsTab::General,
                &[
                    "mode-switcher",
                    "titlebar-settings",
                    "sidebar-cost-meter",
                    "sidebar-settings",
                    "empty-card-import",
                    "empty-card-local",
                    "empty-card-arena",
                ][..],
            ),
            (
                AppMode::Settings,
                SettingsTab::General,
                &[
                    "settings-nav-General",
                    "settings-nav-Usage & Cost",
                    "settings-language",
                    "language-de",
                    "send-mode-enter",
                    "send-mode-mod-enter",
                    "font-size-18",
                    "general-compact-density",
                    "general-auto-title-fast",
                    "settings-check-updates-btn",
                ][..],
            ),
            (
                AppMode::Settings,
                SettingsTab::Appearance,
                &[
                    "prose-size-inc",
                    "ui-zoom-reset",
                    "settings-focus-rings-switch",
                ][..],
            ),
        ] {
            let mut state = localized_state(locale);
            state.active_tree = None;
            state.mode = mode;
            state.settings_tab = tab;
            let mut content = None;
            let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
                let view =
                    cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
                content = Some(view.clone());
                Root::new(view, window, cx)
            });
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                for &id in ids {
                    let bounds = window.find(id).bounds();
                    let (left, right): (f32, f32) = (bounds.left().into(), bounds.right().into());
                    assert!(
                        left >= 0.0 && right <= 1024.5 && right > left,
                        "{}: {id} is cut off ({left}..{right})",
                        locale.tag()
                    );
                }
            })
            .unwrap();
            drop(content);
        }
    }
}

#[gpui_kit::test]
fn sidebar_relative_times_follow_a_language_change(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, localized_state(UiLocale::En));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.set_language(LanguagePreference::Fixed(UiLocale::Ja), window, cx);
        });
        window.render_frame(cx);
        let rows = view.read(cx).state().sidebar_display_rows();
        assert!(
            rows.iter().any(|row| matches!(
                row,
                shale_ui::SidebarDisplayRow::Conversation { relative_time, .. }
                    if *relative_time == UiLocale::Ja.t("time-now").as_ref()
            )),
            "cached sidebar rows must be rebuilt in the new language"
        );
    })
    .unwrap();
}
