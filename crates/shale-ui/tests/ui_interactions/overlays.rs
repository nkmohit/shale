use super::helpers::*;
use super::*;

use gpui_kit::{App, Window};
use shale_core::{MessageId, SearchHit};

#[gpui_kit::test]
fn command_palette_open_filter_keyboard_nav_and_execute(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().command_palette_open);

        // Open palette via Cmd/Ctrl-K
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(window.try_find("shale-command-palette").is_some());
        assert_eq!(view.read(cx).state().command_palette_selected, 0);

        // Move selection with Down / Up arrows: 0 -> 1 -> 2 -> 1 ("Open 4-Model Arena")
        window.press("down", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 1);
        window.press("down", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 2);
        window.press("up", cx);
        assert_eq!(view.read(cx).state().command_palette_selected, 1);

        // Execute selected action with Enter -> opens Arena mode
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);

        // Re-open palette, filter for "Shale Light", execute with Enter -> switches theme
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        let pal_input = view.read(cx).palette_input().clone();
        pal_input.update(cx, |s, cx| s.set_value("Shale Light", window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert!(!view.read(cx).state().is_dark);
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_filter_chips_and_enter_jump_to_conversation(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Ctrl/Cmd+Shift+F is not a binding. Search still opens from the sidebar and palette.
        window.press(&mod_shortcut("shift-f"), cx);
        assert!(!view.read(cx).state().global_search_open);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        assert!(window.try_find("shale-global-search").is_some());
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 4);

        // Filter to User only -> 2 hits
        window.click("search-filter-user", cx);
        let user_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(user_hits.len(), 2);
        assert!(user_hits.iter().all(|h| h.role == Role::User));

        // Filter to Assistant only -> 2 hits
        window.click("search-filter-assistant", cx);
        let assistant_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(assistant_hits.len(), 2);
        assert!(assistant_hits.iter().all(|h| h.role == Role::Assistant));

        // Reset to All then toggle Has Code -> 2 code-bearing hits
        window.click("search-filter-all", cx);
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 4);
        window.click("search-filter-has-code", cx);
        assert!(view.read(cx).state().global_search_has_code_only);
        let code_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(code_hits.len(), 2);

        // Navigate down to second code hit and press Enter to jump to that conversation
        let expected_conv = code_hits[1].conversation_id;
        let expected_msg = code_hits[1].message_id;
        window.press("down", cx);
        assert_eq!(view.read(cx).state().global_search_selected, 1);
        window.press("enter", cx);

        assert!(!view.read(cx).state().global_search_open);
        assert_eq!(view.read(cx).state().mode, AppMode::Chat);
        assert_eq!(
            view.read(cx).state().highlighted_message_id,
            Some(expected_msg)
        );

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == expected_conv
        )));
    })
    .unwrap();
}

/// Builds a conversation whose first question was edited, returning the abandoned question's ID
/// and the tree with the edited question active.
fn edited_conversation_tree() -> (MessageId, ConversationTree) {
    let mut conv = Conversation::new("Edited thread");
    let original = Message::user(conv.id, None, "original wording");
    let edited = Message::user(conv.id, None, "edited wording");
    let original_id = original.id;
    conv.active_leaf = Some(edited.id);
    let tree = ConversationTree::from_messages(conv, vec![original, edited]).expect("valid tree");
    (original_id, tree)
}

fn hit_for(tree: &ConversationTree, message_id: MessageId) -> SearchHit {
    SearchHit {
        conversation_id: tree.conversation().id,
        conversation_title: tree.conversation().title.clone(),
        message_id,
        snippet: "<mark>original</mark> wording".into(),
        role: Role::User,
        created_at: chrono::Utc::now(),
    }
}

/// Opens Global Search with `hit` as its only result, then presses Enter on it.
fn open_only_search_hit(
    view: &Entity<ShaleRootView>,
    hit: SearchHit,
    window: &mut Window,
    cx: &mut App,
) {
    view.update(cx, |v, cx| {
        v.open_global_search(window, cx);
        v.state_mut().search_hits = vec![hit];
    });
    window.render_frame(cx);
    window.press("enter", cx);
    assert!(!view.read(cx).state().global_search_open);
}

fn reveals(commands: &Mutex<Vec<AppCommand>>, target: MessageId) -> usize {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(
            |c| matches!(c, AppCommand::RevealMessage { message_id, .. } if *message_id == target),
        )
        .count()
}

#[gpui_kit::test]
fn global_search_hit_on_inactive_branch_of_open_conversation_is_revealed(cx: &mut TestAppContext) {
    let (original_id, mut tree) = edited_conversation_tree();
    let mut state = demo_showcase_state();
    state.active_tree = Some(tree.clone());
    state.invalidate_active_path_cache();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        open_only_search_hit(&view, hit_for(&tree, original_id), window, cx);
        assert_eq!(reveals(&commands, original_id), 1);

        // The engine answers with the branch containing the hit active.
        tree.switch_to_branch(original_id).unwrap();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let state = view.read(cx).state();
        assert_eq!(state.active_row_index(original_id), Some(0));
        assert_eq!(state.highlighted_message_id, Some(original_id));
        assert_eq!(state.pending_scroll_message_id, None);
        assert_eq!(reveals(&commands, original_id), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_hit_on_inactive_branch_of_unloaded_conversation_is_revealed(
    cx: &mut TestAppContext,
) {
    let (original_id, mut tree) = edited_conversation_tree();
    let mut state = demo_showcase_state();
    // An open find bar must not take the highlight away from the hit.
    state.in_chat_find_open = true;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        open_only_search_hit(&view, hit_for(&tree, original_id), window, cx);
        // Whether the hit is on the active branch is unknown until the conversation loads.
        assert_eq!(reveals(&commands, original_id), 0);

        // First load: the stored leaf is on the other branch. Second load: the engine's answer.
        for _ in 0..2 {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(tree.clone()),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let state = view.read(cx).state();
            assert_eq!(state.active_row_index(original_id), Some(0));
            assert_eq!(state.highlighted_message_id, Some(original_id));
            assert_eq!(reveals(&commands, original_id), 1);
            tree.switch_to_branch(original_id).unwrap();
        }
        assert_eq!(view.read(cx).state().pending_scroll_message_id, None);
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_hit_on_active_branch_keeps_its_highlight_after_reload(cx: &mut TestAppContext) {
    let (original_id, mut tree) = edited_conversation_tree();
    tree.switch_to_branch(original_id).unwrap();
    let mut state = demo_showcase_state();
    state.active_tree = Some(tree.clone());
    state.invalidate_active_path_cache();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        open_only_search_hit(&view, hit_for(&tree, original_id), window, cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree),
                },
                window,
                cx,
            );
        });
        assert_eq!(
            view.read(cx).state().highlighted_message_id,
            Some(original_id)
        );
        assert_eq!(reveals(&commands, original_id), 0);
    })
    .unwrap();
}

/// A compaction holds back the reload that a search jump asked for, then starts a new root
/// branch. A hit that was already on screen must not bring the old branch back.
#[gpui_kit::test]
fn global_search_hit_on_active_branch_does_not_undo_a_compaction(cx: &mut TestAppContext) {
    let (original_id, mut tree) = edited_conversation_tree();
    tree.switch_to_branch(original_id).unwrap();
    let mut state = demo_showcase_state();
    state.active_tree = Some(tree.clone());
    state.invalidate_active_path_cache();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        open_only_search_hit(&view, hit_for(&tree, original_id), window, cx);

        // The compaction ends first. It sends no `ConversationLoaded`, so the target stays set.
        let summary = Message::system(tree.conversation().id, None, "summary of the branch");
        let summary_id = tree.insert_message(summary.clone()).unwrap();
        let conversation = tree.conversation().clone();
        assert_eq!(conversation.active_leaf, Some(summary_id));
        let events = [
            CoreEvent::MessageAdded {
                conversation_id: conversation.id,
                message: Box::new(summary),
            },
            CoreEvent::ConversationUpdated { conversation },
        ];
        view.update(cx, |v, cx| {
            for event in events {
                v.apply_core_event(event, window, cx);
            }
        });
        assert_eq!(
            view.read(cx).state().pending_scroll_message_id,
            Some(original_id)
        );

        // Then the engine answers the jump with the compacted branch active.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let state = view.read(cx).state();
        let active_tree = state.active_tree.as_ref().expect("tree");
        assert_eq!(active_tree.conversation().active_leaf, Some(summary_id));
        assert_eq!(state.active_row_index(original_id), None);
        assert_eq!(state.highlighted_message_id, None);
        assert_eq!(state.pending_scroll_message_id, None);
        assert_eq!(reveals(&commands, original_id), 0);
    })
    .unwrap();
}

/// The reload that a search jump asked for never arrives when the user moves on first. The
/// leftover target must not pull the view back to the hit's branch.
#[gpui_kit::test]
fn navigating_after_a_search_jump_is_not_undone_by_the_next_reload(cx: &mut TestAppContext) {
    for edits_message in [false, true] {
        let context = format!("edits_message={edits_message}");
        let (original_id, mut tree) = edited_conversation_tree();
        tree.switch_to_branch(original_id).unwrap();
        let mut state = demo_showcase_state();
        state.active_tree = Some(tree.clone());
        state.invalidate_active_path_cache();
        let (handle, view, commands) = mount_window(cx, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            open_only_search_hit(&view, hit_for(&tree, original_id), window, cx);
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).state().pending_scroll_message_id,
                Some(original_id),
                "{context}"
            );

            if edits_message {
                window.press(&mod_shortcut("e"), cx);
                window.render_frame(cx);
                window.click("composer-send-btn", cx);
            } else {
                window.click("branch-next", cx);
            }
            let sent = commands.lock().unwrap().iter().any(|c| match c {
                AppCommand::EditAndBranch { .. } => edits_message,
                AppCommand::SwitchBranch { .. } => !edits_message,
                _ => false,
            });
            assert!(sent, "{context}: the navigation command must be sent");

            // The engine answers the navigation with the branch the user moved to.
            let navigated = view.read(cx).state().active_tree.clone().expect("tree");
            let leaf = navigated.conversation().active_leaf;
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationLoaded {
                        tree: Box::new(navigated),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let state = view.read(cx).state();
            let shown = state.active_tree.as_ref().expect("tree");
            assert_eq!(shown.conversation().active_leaf, leaf, "{context}");
            assert_eq!(state.active_row_index(original_id), None, "{context}");
            assert_eq!(reveals(&commands, original_id), 0, "{context}");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn in_chat_find_bar_match_counting_and_next_prev_navigation(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().in_chat_find_open);

        // Open In-Chat Find via Cmd/Ctrl-F
        window.press(&mod_shortcut("f"), cx);
        assert!(view.read(cx).state().in_chat_find_open);
        assert!(window.try_find("shale-in-chat-find").is_some());

        // Enter query matching multiple messages in the active thread
        let find_input = view.read(cx).in_chat_find_input().clone();
        find_input.update(cx, |s, cx| {
            s.set_value("GPUI", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);

        let total = view.read(cx).state().in_chat_find_matches.len();
        assert!(total >= 2, "expected >= 2 matches for 'GPUI', got {total}");
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("1 / {total}").as_str())
        );
        let first_highlight = view.read(cx).state().highlighted_message_id;
        assert!(first_highlight.is_some());

        // Next match advances counter and moves highlight + scroller target
        window.click("in-chat-find-next", cx);
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("2 / {total}").as_str())
        );
        let second_highlight = view.read(cx).state().highlighted_message_id;
        assert_ne!(first_highlight, second_highlight);

        // Prev match returns to match 1
        window.click("in-chat-find-prev", cx);
        assert_eq!(
            window.find("in-chat-find-counter").label(),
            Some(format!("1 / {total}").as_str())
        );
        assert_eq!(
            view.read(cx).state().highlighted_message_id,
            first_highlight
        );

        // Escape dismisses In-Chat Find cleanly
        window.press("escape", cx);
        assert!(!view.read(cx).state().in_chat_find_open);
        assert!(window.try_find("shale-in-chat-find").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn in_chat_find_counts_all_occurrences_steps_within_and_across_messages_and_highlights_spans(
    cx: &mut TestAppContext,
) {
    let conv = shale_core::Conversation::new("Issue 155 Multi-Occurrence Find");
    let conv_id = conv.id;
    let m0 = shale_core::Message::user(
        conv_id,
        None,
        "Please check verified status: first verified mention, second VERIFIED mention.",
    );
    let mut m1 = shale_core::Message::assistant(
        conv_id,
        Some(m0.id),
        shale_core::ProviderKind::Anthropic,
        "claude-sonnet-5.5",
        "## Verified Report\n\nParagraph verified once, verified twice.\n\n```rust\nlet verified = true;\n```",
        shale_core::MessageStatus::Complete,
    );
    m1.reasoning = Some("Internal note: verified in reasoning block.".into());
    let m1_id = m1.id;
    let m2 = shale_core::Message::user(conv_id, Some(m1_id), "Thanks, verified!");

    let tree = shale_core::ConversationTree::from_messages(conv, vec![m0, m1, m2])
        .expect("valid conversation tree");

    let mut state = demo_showcase_state();
    state.active_tree = Some(tree);
    state.expanded_reasoning.clear();

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Open In-Chat Find and search for "verified"
        window.press(&mod_shortcut("f"), cx);
        let find_input = view.read(cx).in_chat_find_input().clone();
        find_input.update(cx, |s, cx| {
            s.set_value("verified", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);

        // 3 (m0: "verified", "verified", "VERIFIED")
        // + 1 (m1 reasoning)
        // + 4 (m1 content: heading "Verified", "verified", "verified", code "verified")
        // + 1 (m2 content)
        // = 9 occurrences across 3 messages (NOT 3!)
        assert_eq!(view.read(cx).state().in_chat_find_matches.len(), 9);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("1 / 9"));

        // Visible StyledText highlight containers are rendered for matching messages
        assert_eq!(
            window.find("msg-find-highlights-0").label(),
            Some("3 matches highlighted")
        );
        assert_eq!(
            window.find("msg-find-highlights-1").label(),
            Some("4 matches highlighted")
        );

        // Occurrence 1 -> 2 stays inside message 0 at a later byte offset
        let first_match = view
            .read(cx)
            .state()
            .current_in_chat_find_match()
            .expect("first match");
        assert_eq!(first_match.row_ix, 0);
        assert_eq!(first_match.field, shale_ui::InChatFindField::Content);

        window.click("in-chat-find-next", cx);
        window.render_frame(cx);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("2 / 9"));
        let second_match = view
            .read(cx)
            .state()
            .current_in_chat_find_match()
            .expect("second match");
        assert_eq!(second_match.row_ix, 0);
        assert!(second_match.start > first_match.start);

        // Occurrence 2 -> 3 stays inside message 0
        window.click("in-chat-find-next", cx);
        window.render_frame(cx);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("3 / 9"));
        assert_eq!(
            view.read(cx)
                .state()
                .current_in_chat_find_match()
                .map(|m| m.row_ix),
            Some(0)
        );

        // Occurrence 3 -> 4 steps into message 1's reasoning block and auto-expands it
        window.click("in-chat-find-next", cx);
        window.render_frame(cx);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("4 / 9"));
        let fourth_match = view
            .read(cx)
            .state()
            .current_in_chat_find_match()
            .expect("fourth match");
        assert_eq!(fourth_match.row_ix, 1);
        assert_eq!(fourth_match.field, shale_ui::InChatFindField::Reasoning);
        assert!(view.read(cx).state().expanded_reasoning.contains(&m1_id));
        assert_eq!(
            window.find("msg-reasoning-find-highlights-1").label(),
            Some("1 reasoning matches highlighted")
        );

        // Step prev returns to occurrence 3 in message 0
        window.click("in-chat-find-prev", cx);
        window.render_frame(cx);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("3 / 9"));
        assert_eq!(
            view.read(cx)
                .state()
                .current_in_chat_find_match()
                .map(|m| m.row_ix),
            Some(0)
        );

        // Closing Find bar removes highlight containers and collapses auto-expanded reasoning
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().in_chat_find_open);
        assert!(!view.read(cx).state().expanded_reasoning.contains(&m1_id));
        assert!(window.try_find("msg-find-highlights-0").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_mark_tag_parsing_strips_raw_tags_and_highlights_matches(cx: &mut TestAppContext) {
    // Pure unit assertions: raw `<mark>` and `</mark>` must NEVER leak into rendered text segments
    let segs = shale_ui::parse_highlighted_snippet(
        "Fast <mark>virtualized</mark> scrolling with <mark>SumTree</mark>.",
        "virtualized",
    );
    assert_eq!(
        segs,
        vec![
            ("Fast ".into(), false),
            ("virtualized".into(), true),
            (" scrolling with ".into(), false),
            ("SumTree".into(), true),
            (".".into(), false),
        ]
    );
    assert!(
        segs.iter()
            .all(|(s, _)| !s.contains("<mark>") && !s.contains("</mark>"))
    );

    // Unclosed or stray tags also stripped safely without panicking
    let stray = shale_ui::parse_highlighted_snippet("stray </mark> and <mark>unclosed", "q");
    assert!(
        stray
            .iter()
            .all(|(s, _)| !s.contains("<mark>") && !s.contains("</mark>"))
    );

    // Full headless render with `<mark>` hits in demo_showcase_state
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        assert!(window.try_find("shale-global-search").is_some());
        assert!(window.try_find("search-hit-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn six_builtin_themes_switch_live_in_appearance_and_command_palette(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Appearance", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);
        assert!(window.try_find("settings-appearance-view").is_some());

        let expected = [
            ("theme-tile-light", "Shale Light", false),
            ("theme-tile-catppuccin-mocha", "Catppuccin Mocha", true),
            ("theme-tile-gruvbox-dark", "Gruvbox Dark", true),
            ("theme-tile-tokyo-night", "Tokyo Night", true),
            ("theme-tile-rose-pine-dawn", "Rosé Pine Dawn", false),
            ("theme-tile-dark", "Shale Dark", true),
        ];

        let mut prev_bg = cx.theme().background;
        for (tile_id, name, is_dark) in expected {
            window.click(tile_id, cx);
            assert_eq!(view.read(cx).state().active_theme_name, name);
            assert_eq!(view.read(cx).state().is_dark, is_dark);
            assert_eq!(cx.theme().is_dark(), is_dark);
            assert_ne!(
                cx.theme().background,
                prev_bg,
                "expected background color change for theme {name}"
            );
            prev_bg = cx.theme().background;
        }

        // Also switch to Tokyo Night via Command Palette (`Cmd/Ctrl-K`)
        window.press(&mod_shortcut("k"), cx);
        let pal_input = view.read(cx).palette_input().clone();
        pal_input.update(cx, |s, cx| s.set_value("Tokyo Night", window, cx));
        window.render_frame(cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().active_theme_name, "Tokyo Night");
    })
    .unwrap();
}

#[gpui_kit::test]
fn keyboard_cheatsheet_modal_opens_reflects_send_mode_and_dismisses(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().keyboard_cheatsheet_open);

        // Open via Cmd/Ctrl-/ shortcut
        window.press(&mod_shortcut("/"), cx);
        assert!(view.read(cx).state().keyboard_cheatsheet_open);
        assert!(window.try_find("shale-keyboard-cheatsheet").is_some());

        // Dismiss via Escape
        window.press("escape", cx);
        assert!(!view.read(cx).state().keyboard_cheatsheet_open);
        assert!(window.try_find("shale-keyboard-cheatsheet").is_none());

        // Toggle via TitleBar shortcut icon button
        window.click("toggle-shortcuts", cx);
        assert!(view.read(cx).state().keyboard_cheatsheet_open);
        window.press("escape", cx);
        assert!(!view.read(cx).state().keyboard_cheatsheet_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_searches_full_model_conversation_and_preset_lists(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();

    // Add 12 conversations so target is well past the old .take(4) cutoff.
    state.conversations.clear();
    let mut tenth_conv_id = None;
    for i in 1..=12 {
        let conv = Conversation::new(format!(
            "Conversation #{i:02} {}",
            if i == 10 {
                "Tenth Architecture Review"
            } else {
                "Routine Note"
            }
        ));
        let summary = shale_core::ConversationSummary {
            id: conv.id,
            title: conv.title,
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: conv.created_at,
            updated_at: conv.updated_at,
            message_count: i,
            preview: None,
        };
        if i == 10 {
            tenth_conv_id = Some(summary.id);
        }
        state.conversations.push(summary);
    }
    let tenth_conv_id = tenth_conv_id.expect("10th conversation id");

    // Add 12 models with the 10th hosted on a custom OpenAI-compatible provider.
    let mut custom_provider = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    custom_provider.display_name = "Mock Gateway".into();
    let custom_provider_id = custom_provider.id;
    state.providers.push(custom_provider);

    state.models.clear();
    let mut tenth_model = None;
    for i in 1..=12 {
        let model = if i == 10 {
            shale_core::ModelInfo {
                id: "mock-alpha-10".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                display_name: "Alpha Ten".into(),
                context_window: 128_000,
                max_output_tokens: 4096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                pricing: None,
            }
        } else {
            shale_core::ModelInfo {
                id: format!("catalog-model-{i:02}"),
                provider_kind: ProviderKind::OpenAi,
                display_name: format!("Catalog Model {i:02}"),
                context_window: 128_000,
                max_output_tokens: 4096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                pricing: None,
            }
        };
        if i == 10 {
            tenth_model = Some(model.clone());
        }
        state.models.push(model);
    }
    state.models_by_provider_id.insert(
        custom_provider_id,
        vec![tenth_model.expect("10th model info")],
    );

    // Add 10 presets so target is well past the old .take(4) cutoff.
    state.presets.clear();
    let mut tenth_preset_id = None;
    for i in 1..=10 {
        let preset = shale_core::AssistantPreset {
            id: shale_core::PresetId::new(),
            name: if i == 10 {
                "Tenth Preset Auditor".into()
            } else {
                format!("Generic Preset {i}")
            },
            description: format!("Preset #{i} description"),
            icon: "cpu".into(),
            system_prompt: "You are helpful.".into(),
            default_provider: None,
            default_model: None,
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: None,
        };
        if i == 10 {
            tenth_preset_id = Some(preset.id);
        }
        state.presets.push(preset);
    }
    let tenth_preset_id = tenth_preset_id.expect("10th preset id");

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1) Search 10th model by model ID and select via Enter.
        window.press(&mod_shortcut("k"), cx);
        let pal_input = view.read(cx).palette_input().clone();
        pal_input.update(cx, |s, cx| s.set_value("mock-alpha-10", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Model: Alpha Ten")
        );
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(view.read(cx).state().active_model_id, "mock-alpha-10");
        assert_eq!(
            view.read(cx).state().active_provider,
            ProviderKind::OpenAiCompatible
        );

        // 2) Reopen (starts empty) and search 10th model by custom provider name.
        window.press(&mod_shortcut("k"), cx);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");
        pal_input.update(cx, |s, cx| s.set_value("Mock Gateway", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Model: Alpha Ten")
        );

        // 3) Fuzzy search on model ID finds 10th model.
        pal_input.update(cx, |s, cx| s.set_value("mcklph10", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Model: Alpha Ten")
        );

        // 4) Search 10th conversation and execute via Enter.
        pal_input.update(cx, |s, cx| {
            s.set_value("Tenth Architecture Review", window, cx)
        });
        window.render_frame(cx);
        assert!(
            window
                .find("palette-row-0")
                .label()
                .is_some_and(|l| l.contains("Tenth Architecture Review"))
        );
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);

        // 5) Reopen, search 10th preset, execute via Enter.
        window.press(&mod_shortcut("k"), cx);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");
        pal_input.update(cx, |s, cx| s.set_value("Tenth Preset Auditor", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Preset: Tenth Preset Auditor")
        );
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(
            view.read(cx).state().active_preset_id,
            Some(tenth_preset_id)
        );
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SelectConversation { conversation_id } if *conversation_id == tenth_conv_id
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SelectPreset { preset_id } if *preset_id == tenth_preset_id
    )));
}

#[gpui_kit::test]
fn command_palette_clears_query_on_reopen_and_shows_no_match_feedback_on_enter(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let pal_input = view.read(cx).palette_input().clone();

        // Open, type a query, dismiss with Escape -> query clears.
        window.press(&mod_shortcut("k"), cx);
        pal_input.update(cx, |s, cx| s.set_value("alpha", window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");
        assert_eq!(view.read(cx).state().command_palette_query, "");

        // Reopen -> query starts empty and selection is 0.
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");
        assert_eq!(view.read(cx).state().command_palette_selected, 0);

        // Type a non-matching query -> empty state shown, no-match warning not shown yet.
        pal_input.update(cx, |s, cx| s.set_value("zzzz-no-match-999", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("palette-empty-state").is_some());
        assert!(window.try_find("palette-no-match-feedback").is_none());

        // Press Enter with zero matches -> stays open and displays explicit feedback banner.
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(view.read(cx).state().command_palette_no_match_feedback);
        assert!(window.try_find("palette-no-match-feedback").is_some());

        // Non-editing navigation keys keep the no-match feedback visible.
        window.press("left", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().command_palette_no_match_feedback);
        assert!(window.try_find("palette-no-match-feedback").is_some());

        // Editing the query hides no-match feedback immediately.
        pal_input.update(cx, |s, cx| s.set_value("zzzz-no-match-999a", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("palette-no-match-feedback").is_none());
        assert!(window.try_find("palette-empty-state").is_some());

        // Switching to a matching query shows results and executes on Enter.
        pal_input.update(cx, |s, cx| s.set_value("Shale Light", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("palette-no-match-feedback").is_none());

        // Executing with Enter closes palette and clears query for next open.
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");

        // Reopen a third time -> still starts clean and empty.
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        assert_eq!(pal_input.read(cx).value().as_ref(), "");
        assert!(!view.read(cx).state().command_palette_no_match_feedback);
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_never_duplicates_section_headers_or_leaks_provider_names(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();

    // Repro for duplicate SUGGESTED header on query "chat":
    // SUGGESTED has tier-0 ("New chat") and tier-1 ("Search conversations" subtitle "...chats"),
    // while CONVERSATIONS has tier-0 ("New chat review").
    let chat_conv = Conversation::new("New chat review");
    state.conversations.insert(
        0,
        shale_core::ConversationSummary {
            id: chat_conv.id,
            title: chat_conv.title,
            folder_id: None,
            pinned: false,
            preset_id: None,
            created_at: chat_conv.created_at,
            updated_at: chat_conv.updated_at,
            message_count: 2,
            preview: None,
        },
    );

    // Two OpenAI-compatible providers: Groq and OpenRouter.
    // The unlisted model is NOT in Groq's models_by_provider_id list and must not match "Groq".
    let mut groq = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    groq.display_name = "Groq".into();
    let mut openrouter = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    openrouter.display_name = "OpenRouter".into();
    state.providers.push(groq);
    state.providers.push(openrouter);
    state.models.push(shale_core::ModelInfo {
        id: "unlisted-compat-model".into(),
        provider_kind: ProviderKind::OpenAiCompatible,
        display_name: "Unlisted Compat".into(),
        context_window: 128_000,
        max_output_tokens: 4096,
        supports_vision: Some(false),
        supports_tools: true,
        supports_reasoning: false,
        pricing: None,
    });

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
        let pal_input = view.read(cx).palette_input().clone();

        // 1) Query "chat" must never render any section header twice.
        pal_input.update(cx, |s, cx| s.set_value("chat", window, cx));
        window.render_frame(cx);

        let mut headers = Vec::new();
        for idx in 0..16 {
            let id = gpui_kit::SharedString::from(format!("palette-group-header-{idx}"));
            match window.try_find(id) {
                Some(el) => {
                    if let Some(label) = el.label() {
                        headers.push(label.to_owned());
                    }
                }
                None => break,
            }
        }
        assert!(
            headers.iter().any(|h| h == "SUGGESTED"),
            "expected SUGGESTED header in {headers:?}"
        );
        assert!(
            headers.iter().any(|h| h == "CONVERSATIONS"),
            "expected CONVERSATIONS header in {headers:?}"
        );
        let unique: std::collections::HashSet<&str> = headers.iter().map(String::as_str).collect();
        assert_eq!(
            unique.len(),
            headers.len(),
            "duplicate command palette section headers rendered: {headers:?}"
        );

        // 2) Searching "Groq" must NOT match an unlisted OpenAI-compatible model.
        pal_input.update(cx, |s, cx| s.set_value("Groq", window, cx));
        window.render_frame(cx);
        for idx in 0..20 {
            let id = gpui_kit::SharedString::from(format!("palette-row-{idx}"));
            let Some(el) = window.try_find(id) else {
                break;
            };
            assert_ne!(
                el.label(),
                Some("Model: Unlisted Compat"),
                "unlisted OpenAI-compatible model should not inherit Groq provider name"
            );
        }

        // 3) Searching the unlisted model's ID still finds it directly.
        pal_input.update(cx, |s, cx| s.set_value("unlisted-compat-model", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Model: Unlisted Compat")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn titlebar_and_composer_model_pickers_open_filterable_grouped_popover(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let openai_id = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAi)
        .map(|p| p.id)
        .expect("OpenAI provider");
    let providers = state.providers.clone();
    let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
        providers,
        configured_keys: vec![ProviderKind::OpenAi],
        configured_provider_ids: vec![openai_id],
        session_only_provider_ids: Vec::new(),
    });
    state.active_provider = ProviderKind::Anthropic;
    state.active_model_id = "claude-sonnet-4-20250514".into();

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Clicking the titlebar model pill opens the grouped, filterable popover
        // instead of silently cycling the active model.
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());
        assert!(window.try_find("model-picker-group-0").is_some());
        assert_eq!(
            view.read(cx).state().active_model_id,
            "claude-sonnet-4-20250514"
        );

        // Filter by "gpt" and test down/up arrow keyboard navigation before pressing Enter.
        let search_input = view.read(cx).model_picker_input().clone();
        search_input.update(cx, |s, cx| s.set_value("gpt", window, cx));
        window.render_frame(cx);
        let filtered_count = view
            .read(cx)
            .state()
            .filtered_model_picker_options("gpt")
            .len();
        assert!(filtered_count >= 2, "expected at least 2 gpt models");
        assert_eq!(view.read(cx).state().model_picker_selected, 0);
        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().model_picker_selected, 1);
        window.press("up", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().model_picker_selected, 0);
        window.press("enter", cx);
        window.render_frame(cx);

        assert!(window.try_find("model-picker-popover").is_none());
        assert_eq!(view.read(cx).state().active_provider, ProviderKind::OpenAi);
        assert!(view.read(cx).state().active_model_id.contains("gpt"));
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::SavePreferences { .. })),
            "selecting a Chat model should persist preferences"
        );

        // Clicking the composer model pill opens the same popover, and Escape dismisses it
        // without changing the active model.
        let chosen_model = view.read(cx).state().active_model_id.clone();
        window.click("composer-model-picker", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-popover").is_none());
        assert_eq!(view.read(cx).state().active_model_id, chosen_model);
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_multi_window_interleaved_out_of_order_delivery(cx: &mut TestAppContext) {
    let mut state_a = shale_ui::ShaleUiState::default();
    state_a.multi_window_scoped = true;
    let mut state_b = shale_ui::ShaleUiState::default();
    state_b.multi_window_scoped = true;
    let win_a_id = state_a.window_id;
    let win_b_id = state_b.window_id;
    assert_ne!(win_a_id, win_b_id);

    let (handle_a, view_a, cmds_a) = mount_window(cx, state_a);
    let (handle_b, view_b, cmds_b) = mount_window(cx, state_b);

    // Interleave A1 ("alpha"), B1 ("beta"), A2 ("alpha2") across both open Global Search overlays.
    cx.update_window(handle_a.into(), |_, window, cx| {
        window.render_frame(cx);
        view_a.update(cx, |v, cx| v.open_global_search(window, cx));
        let input = view_a.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("alpha", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();

    cx.update_window(handle_b.into(), |_, window, cx| {
        window.render_frame(cx);
        view_b.update(cx, |v, cx| v.open_global_search(window, cx));
        let input = view_b.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("beta", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();

    cx.update_window(handle_a.into(), |_, window, cx| {
        let input = view_a.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("alpha2", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();

    let search_cmds_a: Vec<(shale_core::WindowId, u64, String)> = cmds_a
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SearchConversations {
                window_id,
                request_seq,
                query,
                ..
            } => Some((*window_id, *request_seq, query.clone())),
            _ => None,
        })
        .collect();
    let search_cmds_b: Vec<(shale_core::WindowId, u64, String)> = cmds_b
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SearchConversations {
                window_id,
                request_seq,
                query,
                ..
            } => Some((*window_id, *request_seq, query.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        search_cmds_a,
        vec![
            (win_a_id, 1, "alpha".to_owned()),
            (win_a_id, 2, "alpha2".to_owned()),
        ]
    );
    assert_eq!(search_cmds_b, vec![(win_b_id, 1, "beta".to_owned())]);

    let make_hit = |title: &str, snippet: &str| shale_core::SearchHit {
        conversation_id: shale_core::ConversationId::new(),
        conversation_title: title.to_owned(),
        message_id: shale_core::MessageId::new(),
        snippet: snippet.to_owned(),
        role: Role::Assistant,
        created_at: chrono::Utc::now(),
    };
    let hit_a1 = make_hit("Alpha Stale", "alpha stale hit");
    let hit_b1 = make_hit("Beta Current", "beta current hit");
    let hit_a2 = make_hit("Alpha Latest", "alpha2 latest hit");

    let ev_a1 = CoreEvent::SearchResults {
        window_id: win_a_id,
        request_seq: 1,
        query: "alpha".into(),
        hits: vec![hit_a1],
        elapsed_ms: 3,
    };
    let ev_b1 = CoreEvent::SearchResults {
        window_id: win_b_id,
        request_seq: 1,
        query: "beta".into(),
        hits: vec![hit_b1.clone()],
        elapsed_ms: 4,
    };
    let ev_a2 = CoreEvent::SearchResults {
        window_id: win_a_id,
        request_seq: 2,
        query: "alpha2".into(),
        hits: vec![hit_a2.clone()],
        elapsed_ms: 5,
    };

    // Deliver out of order: A2 -> B1 -> A1 to BOTH windows.
    for ev in [&ev_a2, &ev_b1, &ev_a1] {
        cx.update_window(handle_a.into(), |_, window, cx| {
            view_a.update(cx, |v, cx| v.apply_core_event(ev.clone(), window, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.update_window(handle_b.into(), |_, window, cx| {
            view_b.update(cx, |v, cx| v.apply_core_event(ev.clone(), window, cx));
            window.render_frame(cx);
        })
        .unwrap();
    }

    cx.update_window(handle_a.into(), |_, _, cx| {
        let state = view_a.read(cx).state();
        assert_eq!(state.search_query, "alpha2");
        assert_eq!(state.search_hits, vec![hit_a2]);
        assert_eq!(state.search_elapsed_ms, 5);
    })
    .unwrap();
    cx.update_window(handle_b.into(), |_, _, cx| {
        let state = view_b.read(cx).state();
        assert_eq!(state.search_query, "beta");
        assert_eq!(state.search_hits, vec![hit_b1]);
        assert_eq!(state.search_elapsed_ms, 4);
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_search_conversations_enter_focuses_global_search_without_creating_chat(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.search_query.clear();
    let initial_conv_count = state.conversations.len();
    let initial_active_conv_id = state.active_conversation_id();
    assert!(
        initial_active_conv_id.is_some(),
        "expected populated active conversation"
    );

    let (handle, view, commands) = mount_window(cx, state);

    // Seed an existing composer draft and render initial frame.
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("existing draft", window, cx));
        window.render_frame(cx);
    })
    .unwrap();

    // 1) Open Command Palette via Cmd/Ctrl-K (separate update_window flushes effects like OS input).
    cx.update_window(handle.into(), |_, window, cx| {
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(
            view.read(cx)
                .palette_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
    })
    .unwrap();

    // 2) Type "Search conversations" via keyboard and verify it is the selected row.
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("Search conversations", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Search conversations")
        );
    })
    .unwrap();

    // 3) Press Return ONCE and exit update_window so GPUI flushes all queued InputEvent effects.
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();

    // 4) Verify Global Search is open & focused (NOT composer), no new chat was created,
    //    active conversation & draft survived, and immediate typing goes into Global Search.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root = view.read(cx);
        assert!(!root.state().command_palette_open);
        assert!(root.state().global_search_open);
        assert!(window.try_find("shale-global-search").is_some());
        assert!(
            root.state().pending_create_request_id.is_none(),
            "running Search conversations must not start a new conversation"
        );
        assert_eq!(
            root.state().active_conversation_id(),
            initial_active_conv_id,
            "active conversation must remain intact"
        );
        assert_eq!(root.state().conversations.len(), initial_conv_count);
        assert!(
            root.global_search_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            "Global Search input must own keyboard focus"
        );
        assert!(
            !root
                .composer_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window),
            "Composer must NOT steal focus when opening Global Search"
        );

        let create_count = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::CreateConversation { .. }))
            .count();
        assert_eq!(
            create_count, 0,
            "expected zero CreateConversation commands after running Search conversations"
        );

        // Immediately type "xyz" without clicking anywhere.
        window.input("xyz", cx);
        window.render_frame(cx);
    })
    .unwrap();

    // 5) After effects flush from typing "xyz", verify query landed in Global Search and
    //    composer draft remained untouched.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root = view.read(cx);
        assert_eq!(root.global_search_input().read(cx).value().as_ref(), "xyz");
        assert_eq!(root.state().search_query, "xyz");
        assert_eq!(
            root.composer_input().read(cx).value().as_ref(),
            "existing draft",
            "previous composer draft must remain unchanged"
        );
        assert_eq!(
            root.state().active_conversation_id(),
            initial_active_conv_id
        );
        assert_eq!(root.state().conversations.len(), initial_conv_count);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    let create_count = cmds
        .iter()
        .filter(|c| matches!(c, AppCommand::CreateConversation { .. }))
        .count();
    assert_eq!(create_count, 0);
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::SearchConversations { query, .. } if query == "xyz")),
        "expected SearchConversations command for typed query 'xyz'"
    );
}

#[gpui_kit::test]
fn command_palette_enter_executes_selected_action_exactly_once_after_effect_flush(
    cx: &mut TestAppContext,
) {
    let state = demo_showcase_state();
    let initial_active_conv_id = state.active_conversation_id();
    let (handle, view, commands) = mount_window(cx, state);

    // 1) Running "Open 4-Model Arena" via Return must stay in Arena mode and not create a chat.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("Open 4-Model Arena", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Open 4-Model Arena")
        );
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root = view.read(cx);
        assert!(!root.state().command_palette_open);
        assert_eq!(root.state().mode, AppMode::Arena);
        assert_eq!(
            root.state().active_conversation_id(),
            initial_active_conv_id
        );
    })
    .unwrap();
    assert_eq!(
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::CreateConversation { .. }))
            .count(),
        0
    );

    // 2) Running "New chat" via Return must emit CreateConversation exactly once (never twice).
    cx.update_window(handle.into(), |_, window, cx| {
        window.press(&mod_shortcut("k"), cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("New chat", cx);
        window.render_frame(cx);
        assert_eq!(window.find("palette-row-0").label(), Some("New chat"));
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().command_palette_open);
    })
    .unwrap();
    assert_eq!(
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, AppCommand::CreateConversation { .. }))
            .count(),
        1,
        "running New chat once from Cmd-K must emit exactly one CreateConversation command"
    );
}

#[gpui_kit::test]
fn global_search_enter_jumps_to_hit_exactly_once_after_effect_flush(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        assert!(
            view.read(cx)
                .global_search_input()
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.press("enter", cx);
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().global_search_open);
    })
    .unwrap();

    let select_count = commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| matches!(c, AppCommand::SelectConversation { .. }))
        .count();
    assert_eq!(
        select_count, 1,
        "pressing Return in Global Search must emit SelectConversation exactly once"
    );
}

#[gpui_kit::test]
fn global_search_says_when_results_are_incomplete_and_repeats_itself(cx: &mut TestAppContext) {
    use shale_core::SearchIndexStatus;

    let mut state = demo_showcase_state();
    let window_id = state.window_id;
    let hits = std::mem::take(&mut state.search_hits);
    let (handle, view, commands) = mount_window(cx, state);
    let results = |request_seq, hits: &[shale_core::SearchHit]| CoreEvent::SearchResults {
        window_id,
        request_seq,
        query: "编程".into(),
        hits: hits.to_vec(),
        elapsed_ms: 1,
    };
    let status = |status| CoreEvent::SearchIndexStatusChanged { status };
    let searches = || {
        let commands = commands.lock().unwrap();
        commands
            .iter()
            .filter_map(|c| match c {
                AppCommand::SearchConversations {
                    request_seq, query, ..
                } => Some((*request_seq, query.clone())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        let input = view.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("编程", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();
    let first_seq = searches().last().expect("a search was sent").0;

    cx.update_window(handle.into(), |_, window, cx| {
        let apply = |event, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
        };
        let notice = |window: &gpui_kit::Window| {
            window
                .try_find("search-incomplete-notice")
                .and_then(|n| n.label().map(str::to_owned))
        };

        // No hits yet, but older messages are still being prepared.
        let updating = SearchIndexStatus::Updating { percent: 40 };
        apply(status(updating), window, cx);
        apply(results(first_seq, &[]), window, cx);
        assert!(notice(window).is_some_and(|n| n.contains("40% done")));
        assert!(window.try_find("search-no-matches").is_none());

        // The notice also stays next to hits, and after the update has stopped.
        apply(status(SearchIndexStatus::Paused), window, cx);
        apply(results(first_seq, &hits[1..]), window, cx);
        assert!(notice(window).is_some());
        assert!(window.try_find("search-hit-0").is_some());
        window.press("down", cx);
        let selected = view.read(cx).state().global_search_selected;
        assert_eq!(selected, 1);

        // The end of the update repeats the search and keeps the selected hit.
        apply(status(SearchIndexStatus::Ready), window, cx);
        assert_eq!(searches().last(), Some(&(first_seq + 1, "编程".to_owned())));
        assert!(notice(window).is_some());
        apply(results(first_seq + 1, &hits), window, cx);
        assert!(notice(window).is_none());
        assert_eq!(view.read(cx).state().global_search_selected, 2);

        // Only a complete answer may say that nothing matches.
        apply(results(first_seq + 1, &[]), window, cx);
        assert!(window.try_find("search-no-matches").is_some());
        assert_eq!(searches().last().unwrap().0, first_seq + 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_shows_model_and_provider_changes_while_open(cx: &mut TestAppContext) {
    let provider = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    let mut model = shale_core::builtin_model_catalog().remove(0);
    model.provider_kind = ProviderKind::OpenAiCompatible;
    model.id = "wyvern-1".into();
    model.display_name = "Wyvern One".into();
    let mut state = shale_ui::ShaleUiState::default();
    state.providers = vec![provider.clone()];
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |s, cx| s.set_value("wyvern", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("palette-row-0").is_none());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(provider.id),
                    provider: ProviderKind::OpenAiCompatible,
                    models: vec![model],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Model: Wyvern One"),
            "a model that arrives while the palette is open must be listed"
        );

        // The provider name is part of the search text.
        input.update(cx, |s, cx| s.set_value("basilisk", window, cx));
        window.render_frame(cx);
        assert!(window.try_find("palette-row-0").is_none());
        let mut renamed = provider;
        renamed.display_name = "Basilisk Gateway".into();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ProvidersUpdated {
                    providers: vec![renamed],
                    configured_keys: Default::default(),
                    configured_provider_ids: Default::default(),
                    session_only_provider_ids: vec![],
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window.try_find("palette-row-0").is_some(),
            "a renamed provider must be found while the palette is open"
        );

        // Direct changes through `state_mut` count too.
        view.update(cx, |v, _| v.state_mut().providers.clear());
        window.render_frame(cx);
        assert!(window.try_find("palette-row-0").is_none());
    })
    .expect("update window");
}
