use super::helpers::*;
use super::*;

use gpui_kit::base::LayoutDirection;
use shale_core::{AppPreferences, UiLocale};
use shale_ui::i18n::Translate as _;
use std::sync::{MutexGuard, PoisonError};

/// `gpui-kit` keeps its label language per process, and tests share a process. Tests
/// that apply a language hold this, and leave English behind.
struct AppliedLanguage(#[allow(dead_code)] MutexGuard<'static, ()>);

impl AppliedLanguage {
    fn lock() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        Self(LOCK.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Drop for AppliedLanguage {
    fn drop(&mut self) {
        gpui_kit::component::set_locale(UiLocale::En.tag());
    }
}

fn localized_state(language: UiLocale) -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.language = language;
    state
}

fn preferences_event(language: UiLocale) -> CoreEvent {
    CoreEvent::PreferencesLoaded {
        preferences: AppPreferences {
            language,
            ..AppPreferences::default()
        },
    }
}

fn composer_placeholder(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> String {
    let composer = view.read(cx).composer_input().read(cx);
    composer.presentation().placeholder().to_string()
}

#[gpui_kit::test]
fn english_is_displayed_until_a_language_is_chosen(cx: &mut TestAppContext) {
    let _language = AppliedLanguage::lock();
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = SettingsTab::General;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let label = |id: &'static str, window: &mut gpui_kit::Window| {
            window
                .find(id)
                .label()
                .expect("control has a label")
                .to_string()
        };
        assert_eq!(label("settings-nav-Appearance", window), "Appearance");
        assert_eq!(composer_placeholder(&view, cx), "Ask anything");

        // Only English comes from its source language. The others say so.
        assert_eq!(label("language-en", window), "English");
        assert_eq!(
            label("language-de", window),
            "Deutsch (not checked by a native speaker)"
        );
        for id in ["language-zh-CN", "language-ja", "language-es"] {
            assert!(label(id, window).contains("not checked by a native speaker"));
        }

        window.click("language-es", cx);
        window.render_frame(cx);
        assert_eq!(label("settings-nav-Appearance", window), "Apariencia");
        assert_eq!(composer_placeholder(&view, cx), "Pregunta lo que quieras");
        assert!(
            commands.lock().unwrap().iter().any(|c| matches!(
                c,
                AppCommand::SavePreferences { preferences, .. }
                    if preferences.language == UiLocale::Es
            )),
            "choosing a language must persist it"
        );

        window.click("language-en", cx);
        window.render_frame(cx);
        assert_eq!(label("settings-nav-Appearance", window), "Appearance");
    })
    .unwrap();
}

#[gpui_kit::test]
fn saved_language_is_applied_when_preferences_load(cx: &mut TestAppContext) {
    let _language = AppliedLanguage::lock();
    let (handle, view, commands) = mount_window(cx, localized_state(UiLocale::En));

    cx.update_window(handle.into(), |_, window, cx| {
        // As on an Arabic or Hebrew system. The direction also decides how the user's own
        // right-to-left text is aligned and edited, so a left-to-right interface keeps it.
        LayoutDirection::Rtl.set_global(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(preferences_event(UiLocale::ZhCn), window, cx);
        });
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().language, UiLocale::ZhCn);
        assert_eq!(window.find("shale-sidebar").label(), Some("对话侧边栏"));
        assert_eq!(composer_placeholder(&view, cx), "随便问点什么");
        assert_eq!(LayoutDirection::global(cx), LayoutDirection::Rtl);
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

#[gpui_kit::test]
fn new_window_follows_the_active_language_without_changing_it(cx: &mut TestAppContext) {
    let _language = AppliedLanguage::lock();
    let (first, first_view, _) = mount_window(cx, localized_state(UiLocale::En));
    cx.update_window(first.into(), |_, window, cx| {
        first_view.update(cx, |v, cx| v.set_language(UiLocale::Es, window, cx));
    })
    .unwrap();

    // The state that the desktop binary builds for "New Window", before any event arrives.
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.inherit_global_theme = true;
    let (second, second_view, commands) = mount_window(cx, state);
    assert_eq!(&*gpui_kit::component::locale(), "es");
    cx.update_window(second.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(second_view.read(cx).state().language, UiLocale::Es);
        assert_eq!(
            composer_placeholder(&second_view, cx),
            "Pregunta lo que quieras"
        );
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SavePreferences { .. }))
        );
    })
    .unwrap();
    cx.update_window(first.into(), |_, _, cx| {
        assert_eq!(first_view.read(cx).state().language, UiLocale::Es);
    })
    .unwrap();
}

#[gpui_kit::test]
fn warning_that_keys_are_not_saved_stays_in_english(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.language = UiLocale::De;
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let description = |window: &mut gpui_kit::Window| {
            let description = window.find("empty-state-description");
            let label = description.label();
            label.expect("description has a label").to_string()
        };
        assert_eq!(
            description(window),
            UiLocale::De.t("empty-subtitle").as_ref()
        );

        view.update(cx, |v, cx| {
            v.state_mut().secret_store_volatile = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(description(window).contains("this session only"));
    })
    .unwrap();
}

/// Translated labels differ a lot in length, so the controls that must stay
/// reachable are measured in every language at the compact breakpoint and at the
/// smallest window that can be opened.
#[gpui_kit::test]
fn every_locale_fits_compact_windows(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    for (locale, (width, height), zoom) in UiLocale::ALL.iter().flat_map(|&locale| {
        [(1024_f32, 700_f32), (900., 600.)]
            .into_iter()
            .flat_map(move |window_size| [1.0, 1.4].map(|zoom| (locale, window_size, zoom)))
    }) {
        for (mode, tab, ids) in [
            (
                AppMode::Chat,
                SettingsTab::General,
                &[
                    "mode-switcher",
                    "mode-chat",
                    "mode-arena",
                    "titlebar-settings",
                    "sidebar-new-chat",
                    "sidebar-new-chat-label",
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
            state.ui_font_scale = zoom;
            let mut content = None;
            let handle = cx.open_window(size(px(width), px(height)), |window, cx| {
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
                        left >= 0.0 && right <= width + 0.5 && right > left,
                        "{} at {width}x{height}, zoom {zoom}: {id} is cut off ({left}..{right})",
                        locale.tag()
                    );
                    let container = match id {
                        "mode-chat" | "mode-arena" => "mode-switcher",
                        "sidebar-new-chat-label" => "sidebar-new-chat",
                        id if id.starts_with("sidebar-") => "shale-sidebar",
                        id if id.starts_with("settings-nav-") => "settings-nav",
                        _ => continue,
                    };
                    let outer = window.find(container).bounds();
                    assert!(
                        bounds.left() >= outer.left() && bounds.right() <= outer.right(),
                        "{} at {width}x{height}, zoom {zoom}: {id} leaves {container} \
                         ({bounds:?} in {outer:?})",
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
    let _language = AppliedLanguage::lock();
    let mut state = localized_state(UiLocale::En);
    for chat in &mut state.conversations {
        chat.updated_at = chrono::Utc::now();
    }
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let age_width = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            window.render_frame(cx);
            window.find("sidebar-thread-time-1").bounds().size.width
        };
        let english = age_width(window, cx);
        view.update(cx, |v, cx| v.set_language(UiLocale::Ja, window, cx));
        assert_ne!(
            age_width(window, cx),
            english,
            "drawn rows must show their age in the new language"
        );
    })
    .unwrap();
}

/// A window that opens loads the stored preferences again, in every window. They hold the
/// language from before a choice that could not be saved.
#[gpui_kit::test]
fn language_that_could_not_be_saved_stays_when_a_window_opens(cx: &mut TestAppContext) {
    let _language = AppliedLanguage::lock();
    let (first, first_view, _) = mount_window(cx, localized_state(UiLocale::En));
    let load = |view: &Entity<ShaleRootView>,
                language: UiLocale,
                window: &mut gpui_kit::Window,
                cx: &mut gpui_kit::App| {
        view.update(cx, |v, cx| {
            v.apply_core_event(preferences_event(language), window, cx);
        });
        view.read(cx).state().language
    };
    cx.update_window(first.into(), |_, window, cx| {
        load(&first_view, UiLocale::En, window, cx);
        first_view.update(cx, |v, cx| v.set_language(UiLocale::Es, window, cx));
    })
    .unwrap();

    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.inherit_global_theme = true;
    let (second, second_view, _) = mount_window(cx, state);
    for (handle, view) in [(first, &first_view), (second, &second_view)] {
        cx.update_window(handle.into(), |_, window, cx| {
            assert_eq!(load(view, UiLocale::En, window, cx), UiLocale::Es);
            assert_eq!(composer_placeholder(view, cx), "Pregunta lo que quieras");
        })
        .unwrap();
    }

    // A choice that was saved reaches the other window.
    cx.update_window(second.into(), |_, window, cx| {
        second_view.update(cx, |v, cx| v.set_language(UiLocale::De, window, cx));
        assert_eq!(load(&second_view, UiLocale::De, window, cx), UiLocale::De);
    })
    .unwrap();
    cx.update_window(first.into(), |_, window, cx| {
        assert_eq!(load(&first_view, UiLocale::De, window, cx), UiLocale::De);
    })
    .unwrap();
}

/// The changes made before the stored preferences arrive are compared with the state in
/// which the window opened, so choosing English must count as a change.
#[gpui_kit::test]
fn english_chosen_before_the_preferences_arrive_is_saved(cx: &mut TestAppContext) {
    let _language = AppliedLanguage::lock();
    let (first, first_view, _) = mount_window(cx, localized_state(UiLocale::En));
    cx.update_window(first.into(), |_, window, cx| {
        first_view.update(cx, |v, cx| v.set_language(UiLocale::Es, window, cx));
    })
    .unwrap();
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.inherit_global_theme = true;
    let (second, second_view, commands) = mount_window(cx, state);
    cx.update_window(second.into(), |_, window, cx| {
        second_view.update(cx, |v, _| v.state_mut().preferences_hydrated = false);
        second_view.update(cx, |v, cx| v.set_language(UiLocale::En, window, cx));
    })
    .unwrap();
    let commands = commands.lock().unwrap();
    let languages = commands.iter().find_map(|command| match command {
        AppCommand::SavePreferenceChanges { states } => {
            Some(states.iter().map(|s| s.language).collect::<Vec<_>>())
        }
        _ => None,
    });
    assert_eq!(languages, Some(vec![UiLocale::Es, UiLocale::En]));
}
