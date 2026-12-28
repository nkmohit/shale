use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use gpui_kit::base::Root;
use gpui_kit::component::IconName;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{App, Entity, TestAppContext};
use gpui_kit::{Context, Window, prelude::*, px, size};
use shale_core::AppCommand;

use crate::actions::{SHORTCUTS, ShortcutSection, needs_explicit_choice, sounds_consequential};
use crate::state::{AppMode, SendMode, SettingsTab, ShaleUiState};
use crate::views::ShaleRootView;

use super::cheatsheet::shortcut_reference_rows;
use super::palette_commands::{PALETTE_COMMANDS, PaletteAction, PaletteEntry};
use super::palette_match::{
    PaletteQuery, is_fuzzy_subsequence, palette_match_score, rank_and_group_palette_matches,
};

#[gpui_kit::test]
fn palette_names_the_configured_quick_ask_shortcut(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let mut state = crate::state::ShaleUiState::default();
    let mut preferences = state.to_preferences();
    preferences.global_quick_ask_shortcut = "Ctrl+Super+K".into();
    state.apply_core_event(shale_core::CoreEvent::PreferencesLoaded { preferences });
    let expected = crate::state::format_global_shortcut_display("Ctrl+Super+K");

    let mut view = None;
    cx.open_window(gpui_kit::size(px(1200.), px(800.)), |window, cx| {
        let root = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        view = Some(root.clone());
        Root::new(root, window, cx)
    });
    view.expect("view mounted").update(cx, |view, cx| {
        let entry = view
            .filtered_palette_entries(cx)
            .into_iter()
            .find(|entry| matches!(entry.action, PaletteAction::OpenQuickAsk))
            .expect("Quick Ask entry");
        assert_eq!(entry.shortcut.as_deref(), Some(expected.as_str()));
    });
}

fn dummy_entry(group: &'static str, label: &str) -> PaletteEntry {
    PaletteEntry {
        group,
        icon: IconName::Search,
        label: label.into(),
        subtitle: None,
        shortcut: None,
        needs_explicit_choice: false,
        action: PaletteAction::NewChat,
    }
}

/// Actions that deliberately have no fixed palette entry.
const NOT_IN_PALETTE: &[&str] = &[
    // Opens the palette itself.
    "shale::OpenCommandPalette",
    // Closes whatever is open, which would only be the palette.
    "shale::DismissOverlay",
    // Submits the input that has focus, and the palette takes that focus away.
    "shale::SendPrompt",
    // Listed by preset name in the PRESETS group.
    "shale::SelectPreset1",
    "shale::SelectPreset2",
    "shale::SelectPreset3",
    "shale::SelectPreset4",
    "shale::SelectPreset5",
    "shale::SelectPreset6",
    "shale::SelectPreset7",
    "shale::SelectPreset8",
    "shale::SelectPreset9",
];

#[gpui_kit::test]
fn every_action_is_in_the_palette_or_allow_listed(cx: &mut gpui_kit::TestAppContext) {
    let in_palette: HashSet<&str> = PALETTE_COMMANDS
        .iter()
        .filter_map(|command| command.gpui_action)
        .map(|build| build().name())
        .collect();
    cx.update(|cx| {
        let registered: HashSet<&str> = cx
            .all_action_names()
            .iter()
            .copied()
            .filter(|name| name.starts_with("shale::"))
            .collect();
        for name in &registered {
            assert!(
                in_palette.contains(name) != NOT_IN_PALETTE.contains(name),
                "{name} must be in PALETTE_COMMANDS or NOT_IN_PALETTE, and not in both"
            );
        }
        for name in NOT_IN_PALETTE {
            assert!(registered.contains(name), "{name} is not an action");
        }
    });
}

/// Checks the texts the user reads as well as the action name, so that an entry whose name hides
/// what it does, or that has no GPUI action to carry the mark, is still found.
#[test]
fn consequential_palette_entries_are_never_preselected() {
    for command in PALETTE_COMMANDS {
        let action = command.gpui_action.map(|build| build());
        let marked = action
            .as_ref()
            .is_some_and(|action| needs_explicit_choice(action.as_ref()));
        let action_name = action.as_ref().map_or("", |action| action.name());
        let consequential = [
            action_name,
            command.label,
            command.subtitle.unwrap_or_default(),
        ]
        .into_iter()
        .any(sounds_consequential);
        assert!(
            !consequential || marked,
            "\"{}\" needs an action with `needs_explicit_choice` set in SHORTCUTS",
            command.label
        );
    }
}

#[test]
fn in_app_reference_lists_every_bound_shortcut() {
    let mut state = ShaleUiState::default();
    for send_mode in [SendMode::ModEnterSends, SendMode::EnterSends] {
        state.send_mode = send_mode;
        let listed: HashSet<&str> = ShortcutSection::ALL
            .into_iter()
            .flat_map(|section| shortcut_reference_rows(section, &state))
            .map(|(label, _)| label)
            .collect();
        for shortcut in SHORTCUTS {
            let label = match shortcut.label {
                "Quick Ask" => "Quick Ask Spotlight",
                label => label,
            };
            let bound = shortcut.keys_label(cfg!(target_os = "macos")).is_some();
            assert_eq!(listed.contains(label), bound, "{label}");
        }
    }

    let composer = shortcut_reference_rows(ShortcutSection::Composer, &state);
    assert_eq!(composer[0].0, "Send prompt");
    assert_eq!(composer[1].0, "Insert newline");
}

#[test]
fn rank_and_group_never_splits_group_headers() {
    // Reproduces the exact "chat" query scenario where SUGGESTED has tier-0 & tier-1
    // and CHATS has tier-0.
    let matched = vec![
        (0, dummy_entry("SUGGESTED", "New chat")),
        (1, dummy_entry("SUGGESTED", "Search chats")),
        (0, dummy_entry("CHATS", "Rust chat notes")),
        (3, dummy_entry("MODELS", "Claude Haiku")),
        (2, dummy_entry("SUGGESTED", "Open 4-model Arena")),
    ];

    let ranked = rank_and_group_palette_matches(matched, false, 20);
    let mut seen = HashSet::new();
    let mut prev: Option<&str> = None;
    for entry in &ranked {
        if prev != Some(entry.group) {
            assert!(
                seen.insert(entry.group),
                "duplicate group header rendered for {}",
                entry.group
            );
            prev = Some(entry.group);
        }
    }
    assert_eq!(ranked[0].group, "SUGGESTED");
    assert_eq!(ranked[0].label, "New chat");
    assert_eq!(ranked[1].group, "SUGGESTED");
    assert_eq!(ranked[1].label, "Search chats");
    assert_eq!(ranked[2].group, "SUGGESTED");
    assert_eq!(ranked[3].group, "CHATS");
    assert_eq!(ranked[4].group, "MODELS");
}

#[test]
fn entries_that_need_a_choice_do_not_lift_their_group() {
    let approve = PaletteEntry {
        needs_explicit_choice: true,
        ..dummy_entry("ACTIONS", "Approve tool call")
    };
    let matched = vec![
        (0, approve),
        (3, dummy_entry("ACTIONS", "Toggle Control")),
        (0, dummy_entry("CHATS", "Tool comparison")),
    ];
    let labels: Vec<String> = rank_and_group_palette_matches(matched, false, 20)
        .into_iter()
        .map(|entry| entry.label.to_string())
        .collect();
    // The weak ACTIONS match must not outrank the chat only because "Approve" matches well.
    assert_eq!(
        labels,
        ["Tool comparison", "Approve tool call", "Toggle Control"]
    );
}

#[test]
fn fuzzy_subsequence_requires_at_least_three_chars() {
    assert!(!is_fuzzy_subsequence("ab", "alpha beta"));
    assert!(is_fuzzy_subsequence("alp", "alpha beta"));
    assert!(is_fuzzy_subsequence("mcklph10", "mock-alpha-10"));

    let q2 = PaletteQuery::new("ab");
    assert!(palette_match_score("MODELS", "Alpha Beta", None, &[], &q2).is_none());

    let q3 = PaletteQuery::new("alb");
    assert_eq!(
        palette_match_score("MODELS", "Alpha Beta", None, &[], &q3),
        Some(3)
    );
}
/// GPUI keystroke for a badge such as `⌘⇧Space` or `Ctrl+Shift+Space`.
fn keystroke_of(badge: &str) -> String {
    if !cfg!(target_os = "macos") {
        return badge.to_lowercase().replace('+', "-");
    }
    let mut keystroke = String::new();
    let mut rest = badge;
    while let Some(glyph) = rest.chars().next() {
        let modifier = match glyph {
            '⌘' => "cmd-",
            '⇧' => "shift-",
            '⌥' => "alt-",
            '⌃' => "ctrl-",
            _ => break,
        };
        keystroke.push_str(modifier);
        rest = &rest[glyph.len_utf8()..];
    }
    keystroke + &rest.to_lowercase()
}

/// What a palette entry or its key can change, for comparing the two.
#[derive(Debug, PartialEq)]
struct Outcome {
    mode: AppMode,
    settings_tab: SettingsTab,
    sidebar_collapsed: bool,
    show_perf_chip: bool,
    context_budget_open: bool,
    cheatsheet_open: bool,
    quick_ask_open: bool,
    global_search_open: bool,
    windows_requested: usize,
    commands: Vec<std::mem::Discriminant<AppCommand>>,
    /// The demo chat is being answered, so compacting it only says why it has to wait.
    notifications: Vec<String>,
}

/// Mounts a window prepared by `setup`, triggers one entry or key, and reports the result.
fn outcome_of(
    cx: &mut TestAppContext,
    setup: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
    trigger: impl FnOnce(&Entity<ShaleRootView>, &mut Window, &mut App),
) -> Outcome {
    let commands = Arc::new(Mutex::new(Vec::new()));
    let windows = Arc::new(Mutex::new(0));
    let (command_sink, window_sink) = (Arc::clone(&commands), Arc::clone(&windows));
    let mut mounted = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let mut state = crate::state::demo_showcase_state();
        // Nothing is sent before.
        state.providers_loaded = true;
        state.presets_loaded = true;
        state.preferences_hydrated = true;
        // Not the tab that any entry opens.
        state.settings_tab = SettingsTab::Appearance;
        let view = cx.new(|cx| {
            ShaleRootView::with_state(
                state,
                Arc::new(move |command| {
                    command_sink
                        .lock()
                        .unwrap()
                        .push(std::mem::discriminant(&command));
                }),
                window,
                cx,
            )
            .with_new_window_callback(Arc::new(move |_| *window_sink.lock().unwrap() += 1))
        });
        mounted = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = mounted.expect("root view mounted");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |view, cx| setup(view, window, cx));
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        trigger(&view, window, cx);
        // Windows left open would all be redrawn with every later one.
        window.remove_window();
        let state = view.read(cx).state();
        Outcome {
            mode: state.mode,
            settings_tab: state.settings_tab,
            sidebar_collapsed: state.sidebar_collapsed,
            show_perf_chip: state.show_perf_chip,
            context_budget_open: state.context_budget_popover_open,
            cheatsheet_open: state.keyboard_cheatsheet_open,
            quick_ask_open: state.quick_ask_open,
            global_search_open: state.global_search_open,
            windows_requested: *windows.lock().unwrap(),
            commands: commands.lock().unwrap().clone(),
            notifications: state
                .notifications
                .iter()
                .map(|n| n.title.clone())
                .collect(),
        }
    })
    .unwrap()
}

/// Every fixed entry with a key badge, as `(label, badge, action)`.
fn entries_with_badges(
    cx: &mut TestAppContext,
    setup: fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>),
) -> Vec<(String, String, PaletteAction)> {
    let mut found = Vec::new();
    // Group names match all of a group's entries, past the limit of an empty query.
    for query in ["suggested", "actions"] {
        outcome_of(cx, setup, |view, window, cx| {
            view.update(cx, |view, cx| {
                view.ensure_palette_input(window, cx)
                    .update(cx, |input, cx| input.set_value(query, window, cx));
                for entry in view.filtered_palette_entries(cx) {
                    // The other entries run the very action that their key is bound to.
                    if let Some(badge) = entry.shortcut
                        && !matches!(entry.action, PaletteAction::Dispatch(_))
                    {
                        found.push((entry.label.to_string(), badge, entry.action));
                    }
                }
            });
        });
    }
    found
}

#[gpui_kit::test]
fn palette_badges_show_only_keys_that_do_what_the_entry_does(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::register_keybindings(cx);
    });
    type Setup = fn(&mut ShaleRootView, &mut Window, &mut Context<ShaleRootView>);
    let situations: [(&str, usize, Setup); 4] = [
        ("Chat", 12, |_, _, _| {}),
        ("Arena", 10, |view, window, cx| {
            view.set_mode(AppMode::Arena, window, cx);
        }),
        ("Settings", 11, |view, window, cx| {
            view.set_mode(AppMode::Settings, window, cx);
        }),
        ("Quick Ask", 10, |view, window, cx| {
            view.open_quick_ask(window, cx)
        }),
    ];
    for (situation, badge_count, setup) in situations {
        let untouched = outcome_of(cx, setup, |_, _, _| {});
        let entries = entries_with_badges(cx, setup);
        let labels: Vec<&str> = entries.iter().map(|(label, ..)| label.as_str()).collect();
        assert_eq!(labels.len(), badge_count, "{situation}: {labels:?}");
        for (label, badge, action) in entries {
            let from_entry = outcome_of(cx, setup, |view, window, cx| {
                view.update(cx, |view, cx| view.run_palette_action(action, window, cx));
            });
            let from_key = outcome_of(cx, setup, |_, window, cx| {
                window.press(&keystroke_of(&badge), cx);
            });
            assert_eq!(from_key, from_entry, "{situation}: {label} shows {badge}");
            if situation == "Chat" {
                assert_ne!(from_key, untouched, "{label}: {badge} does nothing");
            }
        }
    }
}

#[gpui_kit::test]
fn cheatsheet_lists_folder_moves_and_diff_hunks_independently_and_tracks_custom_bindings(
    cx: &mut TestAppContext,
) {
    use std::collections::BTreeMap;

    use super::cheatsheet::shortcut_reference_rows_live;

    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::register_keybindings(cx);

        let state = ShaleUiState::default();
        let sidebar_rows = shortcut_reference_rows_live(ShortcutSection::Sidebar, &state, cx);
        let artifact_rows = shortcut_reference_rows_live(ShortcutSection::Artifacts, &state, cx);
        let arena_rows = shortcut_reference_rows_live(ShortcutSection::Arena, &state, cx);

        assert!(
            sidebar_rows
                .iter()
                .any(|(label, _)| *label == "Move folder up / down"),
            "Sidebar section must list Move folder up / down: {sidebar_rows:?}"
        );
        assert!(
            sidebar_rows
                .iter()
                .any(|(label, _)| *label == "Indent / outdent folder"),
            "Sidebar section must list Indent / outdent folder: {sidebar_rows:?}"
        );
        assert!(
            artifact_rows
                .iter()
                .any(|(label, _)| *label == "Previous / next diff hunk"),
            "Artifacts section must list Previous / next diff hunk independently: {artifact_rows:?}"
        );
        assert!(
            arena_rows.is_empty(),
            "Arena section stays hidden until an Arena shortcut is bound"
        );

        // Binding an Arena blind mode shortcut makes it appear under Arena in the cheat sheet,
        // while rebinding MoveFolderUp leaves Previous / next diff hunk unchanged.
        let issues = crate::apply_keybindings(
            cx,
            &[shale_core::shortcut::KeymapOverrideBlock {
                context: None,
                bindings: BTreeMap::from([
                    (
                        "alt-shift-b".to_owned(),
                        shale_core::shortcut::KeymapBindingTarget::action(
                            "shale::ToggleArenaBlindMode",
                        ),
                    ),
                    (
                        "alt-shift-up".to_owned(),
                        shale_core::shortcut::KeymapBindingTarget::action("shale::MoveFolderUp"),
                    ),
                ]),
            }],
        );
        assert!(issues.is_empty(), "{issues:?}");

        let arena_rows = shortcut_reference_rows_live(ShortcutSection::Arena, &state, cx);
        assert_eq!(
            arena_rows,
            vec![(
                "Toggle Arena blind mode",
                crate::actions::platform_keystroke_label("alt-shift-b", "alt-shift-b"),
            )]
        );
        let sidebar_rows = shortcut_reference_rows_live(ShortcutSection::Sidebar, &state, cx);
        assert!(sidebar_rows.iter().any(|(label, keys)| {
            *label == "Move folder up / down"
                && keys.contains(&crate::actions::platform_keystroke_label(
                    "alt-shift-up",
                    "alt-shift-up",
                ))
        }));
        let artifact_rows = shortcut_reference_rows_live(ShortcutSection::Artifacts, &state, cx);
        assert!(artifact_rows.iter().any(|(label, keys)| {
            *label == "Previous / next diff hunk"
                && *keys
                    == format!(
                        "{} / {}",
                        crate::actions::platform_keystroke_label("alt-up", "alt-up"),
                        crate::actions::platform_keystroke_label("alt-down", "alt-down")
                    )
        }));
    });
}
