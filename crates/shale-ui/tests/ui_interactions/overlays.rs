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
        // Ctrl/Cmd+Shift+F opens Global Search directly.
        window.press(&mod_shortcut("shift-f"), cx);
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
        assert_eq!(view.read(cx).state().highlighted_message_id, expected_msg);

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
        message_id: Some(message_id),
        snippet: "\u{E000}original\u{E001} wording".into(),
        role: Role::User,
        created_at: chrono::Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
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
        assert_eq!(
            window.find("msg-find-highlights-2").label(),
            Some("1 match highlighted")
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
            Some("1 reasoning match highlighted")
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
fn global_search_snippet_parsing_strips_markers_and_highlights_matches(cx: &mut TestAppContext) {
    // Pure unit assertions: the markers must NEVER leak into rendered text segments
    let segs = shale_ui::parse_highlighted_snippet(
        "Fast \u{E000}virtualized\u{E001} scrolling with \u{E000}SumTree\u{E001}.",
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

    // Literal HTML tags in the message, paired or not, stay plain text.
    assert_eq!(
        shale_ui::parse_highlighted_snippet(
            "</mark> the <mark>tag</mark> to \u{E000}highlight\u{E001} <mark>",
            "highlight",
        ),
        vec![
            ("</mark> the <mark>tag</mark> to ".into(), false),
            ("highlight".into(), true),
            (" <mark>".into(), false),
        ]
    );

    // Unclosed or stray markers are stripped safely without panicking
    assert_eq!(
        shale_ui::parse_highlighted_snippet("stray \u{E001}and \u{E000}unclosed", "q"),
        vec![
            ("stray ".into(), false),
            ("and ".into(), false),
            ("unclosed".into(), true),
        ]
    );

    // Full headless render with highlighted hits in demo_showcase_state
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
fn global_search_wraps_a_match_wider_than_its_row(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.search_hits.truncate(1);
    state.search_hits[0].snippet = format!("\u{E000}{}\u{E001}", "long phrase ".repeat(19));
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        let row = window.find("search-hit-0").bounds();
        let chip = window.find(("search-match", 0usize)).bounds();
        assert!(chip.right() <= row.right(), "{chip:?} overflows {row:?}");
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
            archived: false,
            tags: Vec::new(),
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
                supports_image_output: false,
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
                supports_image_output: false,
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
            default_instance: None,
            default_model: None,
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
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
    // SUGGESTED has tier-0 ("New chat") and tier-1 ("Search chats" subtitle "...chats"),
    // while CONVERSATIONS has tier-0 ("New chat review").
    let chat_conv = Conversation::new("New chat review");
    state.conversations.insert(
        0,
        shale_core::ConversationSummary {
            id: chat_conv.id,
            title: chat_conv.title,
            folder_id: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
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
        supports_image_output: false,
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
            headers.iter().any(|h| h == "CHATS"),
            "expected CHATS header in {headers:?}"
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
        message_id: Some(shale_core::MessageId::new()),
        snippet: snippet.to_owned(),
        role: Role::Assistant,
        created_at: chrono::Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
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
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_b1 = CoreEvent::SearchResults {
        window_id: win_b_id,
        request_seq: 1,
        query: "beta".into(),
        hits: vec![hit_b1.clone()],
        elapsed_ms: 4,
        offset: 0,
        has_more: false,
        query_truncated: false,
    };
    let ev_a2 = CoreEvent::SearchResults {
        window_id: win_a_id,
        request_seq: 2,
        query: "alpha2".into(),
        hits: vec![hit_a2.clone()],
        elapsed_ms: 5,
        offset: 0,
        has_more: false,
        query_truncated: false,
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

    // 2) Type "Search chats" via keyboard and verify it is the selected row.
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("Search chats", cx);
        window.render_frame(cx);
        assert_eq!(window.find("palette-row-0").label(), Some("Search chats"));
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
            "running Search chats must not start a new conversation"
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
            "expected zero CreateConversation commands after running Search chats"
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

    // 1) Running "Open 4-model Arena" via Return must stay in Arena mode and not create a chat.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("Open 4-model Arena", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Open 4-model Arena")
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

/// Opens the palette, types `query`, checks the first row, and runs it with Return.
fn run_palette_command(
    view: &Entity<ShaleRootView>,
    query: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    window.press(&mod_shortcut("k"), cx);
    let palette_input = view.read(cx).palette_input().clone();
    palette_input.update(cx, |input, cx| input.set_value(query, window, cx));
    window.render_frame(cx);
    assert_eq!(window.find("palette-row-0").label(), Some(query));
    window.press("enter", cx);
}

#[gpui_kit::test]
fn command_palette_runs_gpui_actions(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        run_palette_command(&view, "Zoom in", window, cx);
    })
    .unwrap();
    // The palette defers the action, so it runs once the window update above has finished.
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).state().command_palette_open);
        assert!((view.read(cx).state().ui_font_scale - 1.05).abs() < 0.001);
        run_palette_command(&view, "Open Settings", window, cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        run_palette_command(&view, "Export chat", window, cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Data);
    })
    .unwrap();
}

#[gpui_kit::test]
fn keyboard_cheatsheet_fits_a_small_window(cx: &mut TestAppContext) {
    let (handle, _, _) = mount_window(cx, demo_showcase_state());
    cx.simulate_window_resize(handle.into(), size(px(900.), px(600.)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("/"), cx);
        let card = window.find("cheatsheet-modal-card").bounds();
        assert!(card.bottom() <= window.viewport_size().height);
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_paste_raw_targets_the_composer(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("raw text".into()));
        run_palette_command(&view, "Paste raw text", window, cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, _, cx| {
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).value().as_ref(), "raw text");
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_offers_approval_only_while_a_tool_call_is_pending(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(
        cx,
        pending_approval_state(serde_json::json!({ "cmd": "ls" })),
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Return alone does nothing, because the only match is not preselected.
        run_palette_command(&view, "Approve tool call", window, cx);
        assert!(view.read(cx).state().command_palette_open);
        assert!(view.read(cx).state().first_pending_tool_call_id().is_some());
        window.press("down", cx);
        window.press("enter", cx);
        assert!(!view.read(cx).state().command_palette_open);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::ApproveToolCall { .. }))
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.press(&mod_shortcut("k"), cx);
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |input, cx| {
            input.set_value("Approve tool call", window, cx);
        });
        window.render_frame(cx);
        assert!(window.try_find("palette-row-0").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn command_palette_region_entries_continue_from_the_focused_region(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.sidebar_collapsed = false;
    state.inspector_collapsed = true;
    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
    })
    .unwrap();

    // Runs `query` from the palette and reports whether the composer has focus afterwards.
    let composer_focused_after = |query: &str, cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            run_palette_command(&view, query, window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view.read(cx).composer_input().clone();
            composer.read(cx).focus_handle(cx).is_focused(window)
        })
        .unwrap()
    };

    // Three regions are visible, so every third step returns to the composer.
    for query in [
        "Focus previous workspace region",
        "Focus next workspace region",
    ] {
        let visits: Vec<bool> = (0..6).map(|_| composer_focused_after(query, cx)).collect();
        assert_eq!(visits, [false, false, true, false, false, true], "{query}");
    }
}

/// Whether a tool call was approved or denied, which stopping the turn does too.
fn decided_a_tool_call(commands: &Mutex<Vec<AppCommand>>) -> bool {
    commands.lock().unwrap().iter().any(|command| {
        matches!(
            command,
            AppCommand::ApproveToolCall { .. }
                | AppCommand::DenyToolCall { .. }
                | AppCommand::StopGeneration { .. }
        )
    })
}

/// Whether a command to open `conversation` was emitted.
fn opened_conversation(
    commands: &Mutex<Vec<AppCommand>>,
    conversation: shale_core::ConversationId,
) -> bool {
    commands.lock().unwrap().iter().any(|command| {
        matches!(
            command,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == conversation
        )
    })
}

/// Opens the palette and types `query` without running anything.
fn search_palette(
    view: &Entity<ShaleRootView>,
    query: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    view.update(cx, |root, cx| root.open_command_palette(window, cx));
    let palette_input = view.read(cx).palette_input().clone();
    palette_input.update(cx, |input, cx| input.set_value(query, window, cx));
    window.render_frame(cx);
}

fn conversation_summary(title: &str) -> shale_core::ConversationSummary {
    let conversation = Conversation::new(title);
    shale_core::ConversationSummary {
        id: conversation.id,
        title: conversation.title,
        folder_id: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        created_at: conversation.created_at,
        updated_at: conversation.updated_at,
        message_count: 1,
        preview: None,
    }
}

#[gpui_kit::test]
fn command_palette_return_never_decides_a_tool_call_by_itself(cx: &mut TestAppContext) {
    // Each of these chats is also matched by an entry that needs an explicit choice.
    let chats = [
        ("tool", conversation_summary("Tool comparison")),
        (
            "generation",
            conversation_summary("Image generation prompts"),
        ),
        ("stop", conversation_summary("Stop words in Rust")),
        ("quit", conversation_summary("Quitting smoking plan")),
    ];
    for query in [
        "tool",
        "generation",
        "stop",
        "quit",
        "Stop generation",
        "app",
        "call",
        "all",
        "prov",
        "pending",
        "approve",
        "deny",
        "tool call",
        "Approve tool call",
        "Deny tool call",
    ] {
        let mut state = pending_approval_state(json!({ "cmd": "ls" }));
        state
            .conversations
            .extend(chats.iter().map(|(_, chat)| chat.clone()));
        let (handle, view, commands) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            search_palette(&view, query, window, cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!decided_a_tool_call(&commands), "{query}");
        if let Some((_, chat)) = chats.iter().find(|(chat_query, _)| *chat_query == query) {
            assert!(opened_conversation(&commands, chat.id), "{query}");
        }
    }
}

#[gpui_kit::test]
fn command_palette_approval_choice_ends_with_its_tool_call(cx: &mut TestAppContext) {
    let mut state = pending_approval_state(json!({ "cmd": "ls" }));
    let (conversation_id, message_id, _) = state.first_pending_tool_call().unwrap();
    let message = state
        .active_tree
        .as_mut()
        .and_then(|tree| tree.get_mut(message_id))
        .unwrap();
    let second_call =
        shale_core::ToolCallRecord::pending("disk", "remove_files", json!({ "path": "/" }));
    let second_call_id = second_call.id;
    let mut finished_call = message.tool_calls[0].clone();
    finished_call.approval = shale_core::ToolApprovalState::Approved;
    message.tool_calls.push(second_call);
    state.invalidate_active_path_cache();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        search_palette(&view, "Approve tool call", window, cx);
        assert_eq!(
            window.find("palette-row-0").description(),
            Some("Approve run_command from shell")
        );
        window.press("down", cx);
        // Another window approves the first call, so the entry now stands for the second one.
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ToolCallUpdated {
                    conversation_id,
                    message_id,
                    tool_call: finished_call,
                },
                window,
                cx,
            );
        });
        let pending = view.read(cx).state().first_pending_tool_call();
        assert_eq!(pending.map(|(_, _, id)| id), Some(second_call_id));
        window.render_frame(cx);
        window.press("enter", cx);
        // The palette opened before the second call was the one waiting, so it does not offer it.
        window.press("down", cx);
        window.press("enter", cx);
        assert!(window.try_find("palette-row-0").is_none());
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!decided_a_tool_call(&commands));

    // Opening the palette again offers the second call and names it.
    cx.update_window(handle.into(), |_, window, cx| {
        search_palette(&view, "Approve tool call", window, cx);
        assert_eq!(
            window.find("palette-row-0").description(),
            Some("Approve remove_files from disk")
        );
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(commands.lock().unwrap().iter().any(|command| matches!(
        command,
        AppCommand::ApproveToolCall { tool_call_id, .. } if *tool_call_id == second_call_id
    )));
}

#[gpui_kit::test]
fn command_palette_typing_clears_a_choice_to_approve(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, pending_approval_state(json!({ "cmd": "ls" })));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("k"), cx);
    })
    .unwrap();
    // Real typing, unlike `set_value`, sends the change event that clears the choice. The event
    // arrives after the window update that typed the text.
    cx.update_window(handle.into(), |_, window, cx| {
        window.input("approve tool cal", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Approve tool call")
        );
        window.press("down", cx);
        window.input("l", cx);
    })
    .unwrap();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("palette-row-0").label(),
            Some("Approve tool call")
        );
        window.press("enter", cx);
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!decided_a_tool_call(&commands));
}

/// The row of the open palette that shows the entry named `label`.
fn palette_row_of(label: &str, window: &mut gpui_kit::Window) -> Option<usize> {
    (0..20).find(|row| {
        window
            .try_find(gpui_kit::SharedString::from(format!("palette-row-{row}")))
            .is_some_and(|row| row.label() == Some(label))
    })
}

#[gpui_kit::test]
fn command_palette_does_not_offer_a_call_that_arrives_while_it_is_open(cx: &mut TestAppContext) {
    let mut state = pending_approval_state(json!({ "cmd": "ls" }));
    let chat = conversation_summary("Tool comparison");
    state.conversations.push(chat.clone());
    let (conversation_id, message_id, _) = state.first_pending_tool_call().unwrap();
    let message = state
        .active_tree
        .as_mut()
        .and_then(|tree| tree.get_mut(message_id))
        .unwrap();
    let tool_call = message.tool_calls.remove(0);
    state.invalidate_active_path_cache();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        search_palette(&view, "tool", window, cx);
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().first_pending_tool_call_id().is_some());
        assert_eq!(palette_row_of("Approve tool call", window), None);
        assert_eq!(palette_row_of("Deny tool call", window), None);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!decided_a_tool_call(&commands));
    assert!(opened_conversation(&commands, chat.id));
}

#[gpui_kit::test]
fn command_palette_selection_survives_a_decided_tool_call(cx: &mut TestAppContext) {
    let state = pending_approval_state(json!({ "cmd": "ls" }));
    let (conversation_id, message_id, _) = state.first_pending_tool_call().unwrap();
    let mut tool_call = state
        .active_tree
        .as_ref()
        .and_then(|tree| tree.get(message_id))
        .unwrap()
        .tool_calls[0]
        .clone();
    tool_call.approval = shale_core::ToolApprovalState::Approved;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        search_palette(&view, "oo", window, cx);
        assert!(palette_row_of("Approve tool call", window).is_some());
        let row_before = palette_row_of("Zoom out", window).unwrap();
        for _ in 0..20 {
            window.press("down", cx);
            if view.read(cx).state().command_palette_selected == row_before {
                break;
            }
        }
        assert_eq!(
            view.read(cx).state().command_palette_selected,
            row_before,
            "the arrow keys must reach Zoom out"
        );

        // Another window decides the call, which removes the rows above the selected one.
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ToolCallUpdated {
                    conversation_id,
                    message_id,
                    tool_call,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(palette_row_of("Approve tool call", window), None);
        assert_ne!(
            palette_row_of("Zoom out", window),
            Some(row_before),
            "the list must have shifted"
        );
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!decided_a_tool_call(&commands));
    let scale = cx.update(|cx| view.read(cx).state().ui_font_scale);
    assert!((scale - 0.95).abs() < 0.001, "Zoom Out must still run");
}

#[gpui_kit::test]
fn command_palette_keeps_the_selected_row_in_view(cx: &mut TestAppContext) {
    // The smallest size that the app allows for a workspace window.
    let (handle, view, _) = mount_window_with_size(
        cx,
        pending_approval_state(json!({ "cmd": "ls" })),
        size(px(900.), px(600.)),
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        search_palette(&view, "a", window, cx);
        let row_count = (0..)
            .take_while(|row| {
                window
                    .try_find(gpui_kit::SharedString::from(format!("palette-row-{row}")))
                    .is_some()
            })
            .count();
        let rounding = px(0.5);
        let assert_selection_visible = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            let selected = view.read(cx).state().command_palette_selected;
            let row = window
                .find(gpui_kit::SharedString::from(format!(
                    "palette-row-{selected}"
                )))
                .bounds();
            let list = window.find("palette-results-scroll").bounds();
            assert!(list.bottom() <= window.viewport_size().height);
            assert!(
                row.top() >= list.top() - rounding && row.bottom() <= list.bottom() + rounding,
                "row {selected} at {row:?} is outside the list at {list:?}"
            );
            selected
        };

        // Up from the first row wraps to the last one.
        window.press("up", cx);
        assert_eq!(assert_selection_visible(window, cx), row_count - 1);
        let list = window.find("palette-results-scroll").bounds();
        let first = window.find("palette-row-0").bounds();
        assert!(first.bottom() < list.top(), "the list must overflow");

        // Going up passes "Approve tool call", and every row on the way must be visible.
        let approve_row = palette_row_of("Approve tool call", window).unwrap();
        let mut visited = Vec::new();
        for _ in 0..row_count {
            window.press("up", cx);
            visited.push(assert_selection_visible(window, cx));
        }
        assert!(visited.contains(&approve_row));
        // Down wraps from the last row to the first one.
        window.press("down", cx);
        assert_eq!(assert_selection_visible(window, cx), 0);

        // A new search starts at the top again.
        window.press("up", cx);
        search_palette(&view, "a", window, cx);
        assert_eq!(assert_selection_visible(window, cx), 0);
    })
    .unwrap();
}

#[gpui_kit::test]
fn holding_enter_on_edit_and_branch_does_not_send_the_old_message(cx: &mut TestAppContext) {
    use gpui_kit::{InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke, ModifiersChangedEvent};

    let mod_enter = if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    for key in ["enter", mod_enter] {
        let mut state = demo_showcase_state();
        // With a draft, Cmd/Ctrl+Enter in the palette sends that first.
        state.composer_attachments.clear();
        let (handle, view, commands) = mount_window(cx, state);
        let keystroke = Keystroke::parse(key).unwrap();
        // Each key event gets its own window update, so that its effects run before the next one.
        let key_down = |is_held: bool, cx: &mut TestAppContext| {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                let event = KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held,
                    prefer_character_input: false,
                };
                window.dispatch_event(event.to_platform_input(), cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        let sent = || {
            commands.lock().unwrap().iter().any(|command| {
                matches!(
                    command,
                    AppCommand::EditAndBranch { .. } | AppCommand::SendMessage { .. }
                )
            })
        };

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            search_palette(&view, "Edit & branch", window, cx);
            assert_eq!(window.find("palette-row-0").label(), Some("Edit & branch"));
        })
        .unwrap();
        key_down(false, cx);
        // X11 does not mark key repeats as such.
        for is_held in [true, true, false] {
            key_down(is_held, cx);
            let editing = cx.update(|cx| view.read(cx).state().editing_message_id);
            assert!(editing.is_some(), "{key}");
            assert!(!sent(), "{key} was sent by a key repeat");
            assert!(!decided_a_tool_call(&commands), "{key} decided a call");
        }

        // Releasing the modifier first does not end the press. The key may repeat as a plain Enter,
        // or on Wayland still with the modifier.
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_event(ModifiersChangedEvent::default().to_platform_input(), cx);
        })
        .unwrap();
        key_down(true, cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.dispatch_event(
                KeyDownEvent {
                    keystroke: Keystroke::parse("enter").unwrap(),
                    is_held: true,
                    prefer_character_input: false,
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        assert!(!sent(), "{key} was sent after the modifier was released");
        assert!(!decided_a_tool_call(&commands), "{key} decided a call");

        cx.update_window(handle.into(), |_, window, cx| {
            let release = KeyUpEvent {
                keystroke: keystroke.clone(),
            };
            window.dispatch_event(release.to_platform_input(), cx);
        })
        .unwrap();
        key_down(false, cx);
        assert!(sent(), "a new press of {key} must send the edit");
        // All windows share the guard, so the key must be up before the next round.
        cx.update_window(handle.into(), |_, window, cx| {
            let release = KeyUpEvent {
                keystroke: keystroke.clone(),
            };
            window.dispatch_event(release.to_platform_input(), cx);
        })
        .unwrap();
    }
}

/// Opens the palette, types `query`, and reports whether an entry with that label comes first.
fn palette_offers(
    handle: WindowHandle<Root>,
    view: &Entity<ShaleRootView>,
    query: &str,
    cx: &mut TestAppContext,
) -> bool {
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |root, cx| root.open_command_palette(window, cx));
        let palette_input = view.read(cx).palette_input().clone();
        palette_input.update(cx, |input, cx| input.set_value(query, window, cx));
        window.render_frame(cx);
        window
            .try_find("palette-row-0")
            .is_some_and(|row| row.label() == Some(query))
    })
    .unwrap()
}

#[gpui_kit::test]
fn command_palette_hides_entries_that_would_do_nothing(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::ShaleUiState::default());
    assert!(!palette_offers(handle, &view, "Stop generation", cx));

    // The demo conversation is streaming, but Settings has nothing to stop.
    let (handle, view, _) = mount_window(cx, demo_showcase_state());
    for (mode, offered) in [(AppMode::Chat, true), (AppMode::Settings, false)] {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |root, cx| root.set_mode(mode, window, cx));
        })
        .unwrap();
        for query in [
            "Stop generation",
            "Toggle inspector",
            "Toggle context budget breakdown",
            "Toggle artifact pane",
            "Attach file",
            "Focus next workspace region",
            "Focus previous workspace region",
        ] {
            assert_eq!(
                palette_offers(handle, &view, query, cx),
                offered,
                "{query} in {mode:?}"
            );
        }
    }

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |root, cx| root.set_mode(AppMode::Arena, window, cx));
    })
    .unwrap();
    for query in [
        "Toggle inspector",
        "Toggle artifact pane",
        "Attach file",
        "Focus next workspace region",
        "Focus previous workspace region",
    ] {
        assert!(
            !palette_offers(handle, &view, query, cx),
            "{query} in Arena"
        );
    }
    // The menu bar commands only have handlers on macOS.
    assert_eq!(
        palette_offers(handle, &view, "Quit Shale", cx),
        cfg!(target_os = "macos")
    );
}

#[gpui_kit::test]
fn command_palette_offers_stop_while_a_tool_call_is_pending(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(
        cx,
        pending_approval_state(serde_json::json!({ "cmd": "ls" })),
    );
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Return alone does nothing, because stopping would deny the pending call.
        run_palette_command(&view, "Stop generation", window, cx);
        assert!(view.read(cx).state().command_palette_open);
        window.press("down", cx);
        window.press("enter", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::StopGeneration { .. }))
    );
}

#[gpui_kit::test]
fn command_palette_lists_every_settings_section(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let palette = view.read(cx).palette_input().clone();
        for tab in SettingsTab::ALL {
            window.press(&mod_shortcut("k"), cx);
            palette.update(cx, |input, cx| {
                input.set_value(format!("Settings: {}", tab.label()), window, cx);
            });
            window.render_frame(cx);
            window.press("enter", cx);
            assert!(!view.read(cx).state().command_palette_open);
            assert_eq!(view.read(cx).state().mode, AppMode::Settings);
            assert_eq!(view.read(cx).state().settings_tab, *tab);
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn tab_stays_inside_every_open_overlay(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        type Open =
            fn(&mut ShaleRootView, &mut gpui_kit::Window, &mut gpui_kit::Context<ShaleRootView>);
        let overlays: [(&str, Open); 5] = [
            ("command palette", |v, window, cx| {
                v.open_command_palette(window, cx)
            }),
            ("model picker", |v, window, cx| {
                v.open_model_picker(shale_ui::state::ModelPickerTarget::ActiveChat, window, cx)
            }),
            ("global search", |v, window, cx| {
                v.open_global_search(window, cx)
            }),
            ("cheat-sheet", |v, window, cx| {
                v.toggle_keyboard_cheatsheet(window, cx)
            }),
            ("quick ask", |v, window, cx| v.open_quick_ask(window, cx)),
        ];
        for (name, open) in overlays {
            view.update(cx, |v, cx| open(v, window, cx));
            window.render_frame(cx);
            let trap = gpui_kit::base::active_focus_trap(window, cx)
                .unwrap_or_else(|| panic!("{name} must trap focus"));
            for (key, presses) in [("tab", 12), ("shift-tab", 12), ("f6", 1), ("shift-f6", 1)] {
                for _ in 0..presses {
                    window.press(key, cx);
                    assert!(
                        trap.contains_focused(window, cx),
                        "{key} moved focus out of the {name}"
                    );
                }
            }
            window.press("escape", cx);
            assert!(gpui_kit::base::active_focus_trap(window, cx).is_none());
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn closing_an_overlay_returns_focus_to_the_control_that_opened_it(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let pill_focused = |window: &mut gpui_kit::Window| {
            window.find("composer-model-picker").focused() == Some(true)
        };

        // Model picker: Esc, backdrop press, and selection.
        tab_to("composer-model-picker", window, cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().model_picker_target.is_some());
        window.press("escape", cx);
        assert!(view.read(cx).state().model_picker_target.is_none());
        assert!(pill_focused(window), "Esc must return to the model pill");

        window.press("enter", cx);
        window.click_at("model-picker-backdrop", point(px(5.), px(5.)), cx);
        assert!(view.read(cx).state().model_picker_target.is_none());
        assert!(pill_focused(window), "backdrop must return to the pill");

        window.press("enter", cx);
        window.press("down", cx);
        window.press("enter", cx);
        assert!(view.read(cx).state().model_picker_target.is_none());
        assert!(pill_focused(window), "selection must return to the pill");

        // Command palette: Esc and toggling with its own shortcut.
        for close in ["escape".to_owned(), mod_shortcut("k")] {
            window.press(&mod_shortcut("k"), cx);
            assert!(view.read(cx).state().command_palette_open);
            window.press(&close, cx);
            assert!(!view.read(cx).state().command_palette_open);
            assert!(pill_focused(window));
        }

        // Cheat-sheet.
        window.press(&mod_shortcut("/"), cx);
        assert!(view.read(cx).state().keyboard_cheatsheet_open);
        window.press("escape", cx);
        assert!(!view.read(cx).state().keyboard_cheatsheet_open);
        assert!(pill_focused(window));

        // Global search opened from the palette still returns to the pill, not the closed palette.
        window.press(&mod_shortcut("k"), cx);
        let palette = view.read(cx).palette_input().clone();
        palette.update(cx, |input, cx| {
            input.set_value("Search chats", window, cx);
        });
        window.press("enter", cx);
        assert!(view.read(cx).state().global_search_open);
        window.press("escape", cx);
        assert!(!view.read(cx).state().global_search_open);
        assert!(pill_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn overlay_over_quick_ask_returns_focus_through_quick_ask(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        tab_to("composer-model-picker", window, cx);
        view.update(cx, |v, cx| v.open_quick_ask(window, cx));
        let quick_ask = view.read(cx).quick_ask_input().clone();

        // The palette stacks on Quick Ask, so closing it goes back to the Quick Ask input.
        window.press(&mod_shortcut("k"), cx);
        window.press("escape", cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(quick_ask.read(cx).focus_handle(cx).is_focused(window));

        // The cheat-sheet replaces Quick Ask, so closing it goes back to what opened Quick Ask.
        window.press(&mod_shortcut("/"), cx);
        assert!(!view.read(cx).state().quick_ask_open);
        window.press("escape", cx);
        assert_eq!(window.find("composer-model-picker").focused(), Some(true));
    })
    .unwrap();
}

/// Sends one bare press or release of Enter in its own window update, as a platform does. A repeat
/// has no mark, because X11 reports none and `intercept_keystrokes` never shows it.
fn send_enter(
    down: bool,
    modifiers: gpui_kit::Modifiers,
    handle: gpui_kit::AnyWindowHandle,
    cx: &mut TestAppContext,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let keystroke = gpui_kit::Keystroke {
            key: "enter".into(),
            modifiers,
            ..Default::default()
        };
        let event = if down {
            gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                keystroke,
                is_held: false,
                prefer_character_input: false,
            })
        } else {
            gpui_kit::PlatformInput::KeyUp(gpui_kit::KeyUpEvent { keystroke })
        };
        window.dispatch_event(event, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// Opens one overlay and prepares it so that Enter runs an entry and closes it.
type OpenReadyOverlay = fn(&Entity<ShaleRootView>, &mut gpui_kit::Window, &mut gpui_kit::App);

const OVERLAYS_THAT_RUN_AN_ENTRY: [(&str, OpenReadyOverlay); 3] = [
    ("command palette", |view, window, cx| {
        view.update(cx, |v, cx| v.open_command_palette(window, cx));
        let input = view.read(cx).palette_input().clone();
        input.update(cx, |input, cx| input.set_value("Shale Light", window, cx));
    }),
    ("model picker", |view, window, cx| {
        view.update(cx, |v, cx| {
            v.open_model_picker(shale_ui::state::ModelPickerTarget::ActiveChat, window, cx);
        });
    }),
    ("global search", |view, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
    }),
];

fn any_of_these_overlays_open(state: &shale_ui::ShaleUiState) -> bool {
    state.command_palette_open || state.model_picker_target.is_some() || state.global_search_open
}

/// A chat that waits for an approval, with a search hit in that same chat.
fn approval_state_with_search_hit() -> shale_ui::ShaleUiState {
    let mut state = demo_showcase_state();
    state.active_tree = pending_approval_state(json!({"cmd": "ls"})).active_tree;
    let conversation_id = state.active_tree.as_ref().unwrap().conversation().id;
    state.search_hits.truncate(1);
    state.search_hits[0].conversation_id = conversation_id;
    state
}

fn has_command(
    commands: &Arc<Mutex<Vec<AppCommand>>>,
    matches: impl Fn(&AppCommand) -> bool,
) -> bool {
    commands.lock().unwrap().iter().any(matches)
}

/// Holds Enter in the open overlay until it has closed and repeated twice, then releases it.
fn hold_enter_until_repeats(handle: gpui_kit::AnyWindowHandle, cx: &mut TestAppContext) {
    let secondary = cx.update(|cx| gpui_kit::Modifiers::secondary_key(cx));
    send_enter(true, Default::default(), handle, cx);
    send_enter(true, Default::default(), handle, cx);
    // The modifier may go down while Enter is still held.
    send_enter(true, secondary, handle, cx);
    send_enter(false, Default::default(), handle, cx);
}

#[gpui_kit::test]
fn held_enter_in_an_overlay_does_not_send_the_draft(cx: &mut TestAppContext) {
    let is_send = |command: &AppCommand| matches!(command, AppCommand::SendMessage { .. });
    for (name, open) in OVERLAYS_THAT_RUN_AN_ENTRY {
        let (handle, view, commands) = mount_window(cx, demo_showcase_state());
        let composer = view.read_with(cx, |view, _| view.composer_input().clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            composer.update(cx, |input, cx| {
                input.set_value("Half a prompt", window, cx);
                input.focus(window, cx);
            });
            window.render_frame(cx);
            open(&view, window, cx);
        })
        .unwrap();
        hold_enter_until_repeats(handle.into(), cx);
        cx.update_window(handle.into(), |_, window, cx| {
            assert!(
                !any_of_these_overlays_open(view.read(cx).state()),
                "{name} must be closed"
            );
            assert!(
                composer.read(cx).focus_handle(cx).is_focused(window),
                "{name}"
            );
            assert_eq!(
                composer.read(cx).value().as_ref(),
                "Half a prompt",
                "{name}"
            );
        })
        .unwrap();
        assert!(!has_command(&commands, is_send), "{name}");

        // The key was released, so the next press is meant for the composer.
        send_enter(true, Default::default(), handle.into(), cx);
        assert!(has_command(&commands, is_send), "{name}");
        send_enter(false, Default::default(), handle.into(), cx);
    }
}

#[gpui_kit::test]
fn held_enter_in_an_overlay_does_not_press_the_restored_button(cx: &mut TestAppContext) {
    let is_approval = |command: &AppCommand| matches!(command, AppCommand::ApproveToolCall { .. });
    for (name, open) in OVERLAYS_THAT_RUN_AN_ENTRY {
        let (handle, view, commands) = mount_window(cx, approval_state_with_search_hit());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            tab_to("mcp-approve-btn", window, cx);
            open(&view, window, cx);
        })
        .unwrap();
        hold_enter_until_repeats(handle.into(), cx);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                !any_of_these_overlays_open(view.read(cx).state()),
                "{name} must be closed"
            );
            // A search hit opens its chat, and that moves the focus to the composer.
            assert_eq!(
                window.find("mcp-approve-btn").focused(),
                Some(name != "global search"),
                "{name}"
            );
        })
        .unwrap();
        assert!(!has_command(&commands, is_approval), "{name}");

        if name == "global search" {
            continue;
        }
        send_enter(true, Default::default(), handle.into(), cx);
        send_enter(false, Default::default(), handle.into(), cx);
        assert!(has_command(&commands, is_approval), "{name}");
    }
}

#[gpui_kit::test]
fn held_enter_in_the_palette_does_not_reach_the_arena_or_the_slash_menu(cx: &mut TestAppContext) {
    let (_, open_palette) = OVERLAYS_THAT_RUN_AN_ENTRY[0];

    let mut arena_state = demo_showcase_state();
    arena_state.mode = AppMode::Arena;
    let (handle, view, commands) = mount_window(cx, arena_state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let arena_composer = view.read(cx).arena_composer_input().clone();
        arena_composer.update(cx, |input, cx| {
            input.set_value("Half a prompt", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        open_palette(&view, window, cx);
    })
    .unwrap();
    hold_enter_until_repeats(handle.into(), cx);
    let is_run = |command: &AppCommand| matches!(command, AppCommand::RunArena { .. });
    assert!(!has_command(&commands, is_run));

    // The slash menu has its own interceptor, which GPUI also runs for a stopped key.
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());
    let composer = view.read_with(cx, |view, _| view.composer_input().clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        composer.update(cx, |input, cx| {
            input.set_value("/arena", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        open_palette(&view, window, cx);
    })
    .unwrap();
    send_enter(true, Default::default(), handle.into(), cx);
    view.update(cx, |view, cx| {
        assert!(!view.state().command_palette_open);
        view.state_mut().slash_menu_open = true;
        cx.notify();
    });
    send_enter(true, Default::default(), handle.into(), cx);
    view.read_with(cx, |view, _| assert_eq!(view.state().mode, AppMode::Chat));
    send_enter(false, Default::default(), handle.into(), cx);
    send_enter(true, Default::default(), handle.into(), cx);
    view.read_with(cx, |view, _| assert_eq!(view.state().mode, AppMode::Arena));
}

/// The release can go to a file dialog or to another application, which no Shale window hears.
#[gpui_kit::test]
fn another_key_ends_a_held_enter_whose_release_was_lost(cx: &mut TestAppContext) {
    let (_, open_palette) = OVERLAYS_THAT_RUN_AN_ENTRY[0];
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        open_palette(&view, window, cx);
    })
    .unwrap();
    send_enter(true, Default::default(), handle.into(), cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.input("Hello", cx);
        window.press("end", cx);
    })
    .unwrap();
    send_enter(true, Default::default(), handle.into(), cx);
    assert!(has_command(&commands, |command| matches!(
        command,
        AppCommand::SendMessage { .. }
    )));
}

#[gpui_kit::test]
fn held_mod_enter_in_quick_ask_does_not_send_the_chat_draft(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());
    let composer = view.read_with(cx, |view, _| view.composer_input().clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        composer.update(cx, |input, cx| {
            input.set_value("Half a prompt", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);
        view.update(cx, |view, cx| view.open_quick_ask(window, cx));
        window.render_frame(cx);
        let quick_ask = view.read(cx).quick_ask_input().clone();
        quick_ask.update(cx, |input, cx| {
            input.set_value("What is a rope?", window, cx)
        });
    })
    .unwrap();
    let secondary = cx.update(|cx| gpui_kit::Modifiers::secondary_key(cx));
    for _ in 0..3 {
        send_enter(true, secondary, handle.into(), cx);
    }
    view.read_with(cx, |view, _| assert!(!view.state().quick_ask_open));
    composer.read_with(cx, |input, _| {
        assert_eq!(input.value().as_ref(), "Half a prompt");
    });
    assert!(!has_command(&commands, |command| matches!(
        command,
        AppCommand::SendMessage { .. }
    )));
}

/// A held Enter stays usable where the focus does not move.
#[gpui_kit::test]
fn held_enter_still_repeats_in_the_control_it_began_in(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.send_mode = shale_core::SendMode::ModEnterSends;
    let (handle, view, _) = mount_window(cx, state);
    let composer = view.read_with(cx, |view, _| view.composer_input().clone());
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        composer.update(cx, |input, cx| input.focus(window, cx));
    })
    .unwrap();
    for _ in 0..3 {
        send_enter(true, Default::default(), handle.into(), cx);
    }
    composer.read_with(cx, |input, _| assert_eq!(input.value().as_ref(), "\n\n\n"));
}

#[gpui_kit::test]
fn global_search_filters_work_from_the_keyboard(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        let input_focus = window.focused(cx).expect("search input is focused");
        assert!(!view.read(cx).state().filtered_search_hits().is_empty());

        tab_to("search-filter-assistant", window, cx);
        window.press("enter", cx);
        let state = view.read(cx).state();
        assert!(
            state.global_search_open,
            "Enter on a filter must not open the selected hit"
        );
        assert_eq!(state.global_search_role_filter, Some(Role::Assistant));

        tab_to("search-filter-has-code", window, cx);
        window.press("space", cx);
        assert!(view.read(cx).state().global_search_has_code_only);

        tab_to("search-filter-all", window, cx);
        window.press("enter", cx);
        let state = view.read(cx).state();
        assert_eq!(state.global_search_role_filter, None);
        assert!(!state.global_search_has_code_only);

        // A pointer press on a filter leaves focus in the search input.
        input_focus.focus(window, cx);
        window.click("search-filter-user", cx);
        assert_eq!(
            view.read(cx).state().global_search_role_filter,
            Some(Role::User)
        );
        assert!(input_focus.is_focused(window));
    })
    .unwrap();
}

#[gpui_kit::test]
fn focus_falls_back_to_the_workspace_when_its_control_disappears(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        tab_to("sidebar-cost-meter", window, cx);
        window.press(&mod_shortcut("b"), cx);
        assert!(view.read(cx).state().sidebar_collapsed);

        // Shortcuts only work while focus is inside the workspace view.
        window.press(&mod_shortcut("k"), cx);
        assert!(view.read(cx).state().command_palette_open);
    })
    .unwrap();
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
        offset: 0,
        has_more: false,
        query_truncated: false,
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

/// Two calls in one reply, where the palette's "Approve tool call" answers the first one.
fn state_with_two_pending_calls() -> shale_ui::ShaleUiState {
    let mut state = pending_approval_state(json!({ "cmd": "ls" }));
    let (_, message_id, _) = state.first_pending_tool_call().unwrap();
    state
        .active_tree
        .as_mut()
        .and_then(|tree| tree.get_mut(message_id))
        .unwrap()
        .tool_calls
        .push(shale_core::ToolCallRecord::pending(
            "disk",
            "remove_files",
            json!({ "path": "/" }),
        ));
    state.invalidate_active_path_cache();
    state
}

fn approvals(commands: &Mutex<Vec<AppCommand>>) -> usize {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter(|command| matches!(command, AppCommand::ApproveToolCall { .. }))
        .count()
}

#[gpui_kit::test]
fn holding_the_key_that_ran_the_approve_entry_leaves_the_next_call_alone(cx: &mut TestAppContext) {
    use gpui_kit::{InputEvent as _, KeyDownEvent, Keystroke, ModifiersChangedEvent};

    let mod_enter = if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    };
    for key in ["enter", mod_enter] {
        let (handle, view, commands) = mount_window(cx, state_with_two_pending_calls());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            search_palette(&view, "Approve tool call", window, cx);
            window.press("down", cx);
        })
        .unwrap();
        for repeat in 0..6 {
            cx.update_window(handle.into(), |_, window, cx| {
                window.render_frame(cx);
                if repeat == 3 {
                    // On Wayland the repeats keep the modifier after its release.
                    window.dispatch_event(ModifiersChangedEvent::default().to_platform_input(), cx);
                }
                let event = KeyDownEvent {
                    keystroke: Keystroke::parse(key).unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                };
                window.dispatch_event(event.to_platform_input(), cx);
            })
            .unwrap();
            cx.run_until_parked();
            assert_eq!(approvals(&commands), 1, "{key}, press {repeat}");
        }
        view.read_with(cx, |view, _| {
            assert!(!view.state().command_palette_open);
            assert!(view.state().first_pending_tool_call().is_some());
        });
        // End this press before the next window, because all windows share the guard.
        cx.update_window(handle.into(), |_, window, cx| {
            let keystroke = Keystroke::parse(key).unwrap();
            window.dispatch_event(gpui_kit::KeyUpEvent { keystroke }.to_platform_input(), cx);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn command_palette_answers_a_call_while_the_composer_holds_a_draft(cx: &mut TestAppContext) {
    for (query, approves) in [("Approve tool call", true), ("Deny tool call", false)] {
        let (handle, view, commands) =
            mount_window(cx, pending_approval_state(json!({ "cmd": "ls" })));
        let composer = view.read_with(cx, |view, _| view.composer_input().clone());
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            composer.update(cx, |input, cx| input.set_value("Draft", window, cx));
            search_palette(&view, query, window, cx);
            window.press("down", cx);
            window.press("enter", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            commands
                .lock()
                .unwrap()
                .iter()
                .any(|command| match command {
                    AppCommand::ApproveToolCall { .. } => approves,
                    AppCommand::DenyToolCall { .. } => !approves,
                    _ => false,
                }),
            "{query}"
        );
        composer.read_with(cx, |input, _| assert_eq!(input.value().as_ref(), "Draft"));
    }
}

#[gpui_kit::test]
fn command_palette_enter_brings_a_hidden_approve_row_back_before_it_runs(cx: &mut TestAppContext) {
    use gpui_kit::{InputEvent as _, KeyDownEvent, KeyUpEvent, Keystroke, ScrollDelta};

    let (handle, view, commands) = mount_window_with_size(
        cx,
        pending_approval_state(json!({ "cmd": "ls" })),
        size(px(900.), px(600.)),
    );
    let enter = Keystroke::parse("enter").unwrap();
    let enter_down = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let event = KeyDownEvent {
                keystroke: enter.clone(),
                is_held: false,
                prefer_character_input: false,
            };
            window.dispatch_event(event.to_platform_input(), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    // Whether the row is completely inside the list.
    let approve_row_visible = |cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let row = palette_row_of("Approve tool call", window).unwrap();
            let row = window
                .find(gpui_kit::SharedString::from(format!("palette-row-{row}")))
                .bounds();
            let list = window.find("palette-results-scroll").bounds();
            row.top() >= list.top() - px(0.5) && row.bottom() <= list.bottom() + px(0.5)
        })
        .unwrap()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        search_palette(&view, "a", window, cx);
        let approve_row = palette_row_of("Approve tool call", window).unwrap();
        for _ in 0..200 {
            if view.read(cx).state().command_palette_selected == approve_row {
                break;
            }
            window.press("down", cx);
        }
        assert_eq!(
            view.read(cx).state().command_palette_selected,
            approve_row,
            "the arrow keys must reach the entry"
        );
    })
    .unwrap();
    assert!(approve_row_visible(cx));

    // Scroll to whichever end of the list is further from the row.
    for distance in [px(-10_000.), px(10_000.)] {
        cx.update_window(handle.into(), |_, window, cx| {
            let distance = ScrollDelta::Pixels(point(px(0.), distance));
            window.scroll("palette-results-scroll", distance, cx);
        })
        .unwrap();
        if !approve_row_visible(cx) {
            break;
        }
    }
    assert!(!approve_row_visible(cx), "the row must be scrolled away");

    // The first press only shows the row again, and holding it changes nothing.
    for _ in 0..3 {
        enter_down(cx);
        assert!(!decided_a_tool_call(&commands));
        assert!(approve_row_visible(cx));
    }
    cx.update_window(handle.into(), |_, window, cx| {
        let keystroke = enter.clone();
        window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
    })
    .unwrap();
    enter_down(cx);
    assert!(decided_a_tool_call(&commands));
}

#[gpui_kit::test]
fn global_search_filter_chips_requery_engine_with_sql_filters(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    state.search_query = String::new();
    state.search_hits = vec![SearchHit {
        conversation_id: shale_core::ConversationId::new(),
        conversation_title: "Distant Code Chat".into(),
        message_id: Some(MessageId::new()),
        snippet: "tokio runtime prose only without backticks…".into(),
        role: Role::User,
        created_at: chrono::Utc::now(),
        has_code: true,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    }];
    let (handle, view, commands) = mount_window(cx, state);
    let search_cmds = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| match c {
                AppCommand::SearchConversations {
                    query,
                    limit,
                    role,
                    has_code,
                    ..
                } => Some((query.clone(), *limit, *role, *has_code)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);

        // Clicking filters while query is empty updates local state without emitting commands.
        window.click("search-filter-all", cx);
        window.click("search-filter-user", cx);
        assert!(search_cmds().is_empty());

        // Reset filter to All, then type a query so subsequent chip clicks re-query.
        window.click("search-filter-all", cx);
        let input = view.read(cx).global_search_input().clone();
        input.update(cx, |s, cx| {
            s.set_value("tokio", window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
        window.render_frame(cx);
    })
    .unwrap();

    // `InputEvent::Change` is delivered after the update closure above finishes.
    assert_eq!(search_cmds(), vec![("tokio".to_owned(), 50, None, false)]);

    cx.update_window(handle.into(), |_, window, cx| {
        // Clicking All while already unfiltered does not emit a redundant query.
        window.click("search-filter-all", cx);
        window.click("search-filter-user", cx);
        window.click("search-filter-has-code", cx);
        window.render_frame(cx);

        // The distant-code hit (not in active_tree, no backticks in snippet) stays visible.
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 1);
        assert!(window.try_find("search-hit-0").is_some());

        window.click("search-filter-assistant", cx);
        window.click("search-filter-all", cx);
        window.render_frame(cx);
    })
    .unwrap();

    assert_eq!(
        search_cmds(),
        vec![
            ("tokio".to_owned(), 50, None, false),
            ("tokio".to_owned(), 50, Some(Role::User), false),
            ("tokio".to_owned(), 50, Some(Role::User), true),
            ("tokio".to_owned(), 50, Some(Role::Assistant), true),
            ("tokio".to_owned(), 50, None, false),
        ]
    );
}

#[gpui_kit::test]
fn global_search_renders_source_badges_and_title_hit_opens_conversation(cx: &mut TestAppContext) {
    use shale_core::SearchHitSource;

    let mut state = demo_showcase_state();
    let title_conv_id = shale_core::ConversationId::new();
    let msg_conv_id = shale_core::ConversationId::new();
    state.search_query = "roadmap".into();
    state.search_hits = vec![
        SearchHit {
            conversation_id: title_conv_id,
            conversation_title: "Quarterly roadmap".into(),
            message_id: None,
            snippet: "Quarterly \u{E000}roadmap\u{E001}".into(),
            role: Role::System,
            created_at: chrono::Utc::now(),
            has_code: false,
            source: SearchHitSource::Title,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: msg_conv_id,
            conversation_title: "Diagnostics".into(),
            message_id: Some(MessageId::new()),
            snippet: "bisect \u{E000}roadmap\u{E001}".into(),
            role: Role::Assistant,
            created_at: chrono::Utc::now(),
            has_code: false,
            source: SearchHitSource::Reasoning,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: msg_conv_id,
            conversation_title: "Diagnostics".into(),
            message_id: Some(MessageId::new()),
            snippet: "ECONNREFUSED \u{E000}roadmap\u{E001}".into(),
            role: Role::Assistant,
            created_at: chrono::Utc::now(),
            has_code: false,
            source: SearchHitSource::ToolOutput,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
        SearchHit {
            conversation_id: msg_conv_id,
            conversation_title: "Specs".into(),
            message_id: Some(MessageId::new()),
            snippet: "\u{E000}roadmap\u{E001}.pdf".into(),
            role: Role::User,
            created_at: chrono::Utc::now(),
            has_code: false,
            source: SearchHitSource::Attachment,
            more_in_conversation: 0,
            archived: false,
            folder_id: None,
            tags: Vec::new(),
        },
    ];
    let (handle, view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |root, cx| {
            root.state.global_search_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        for idx in 0usize..4 {
            assert!(
                window.try_find(("search-hit-source", idx)).is_some(),
                "expected source badge for hit {idx}"
            );
        }
        window.press("enter", cx);
        assert!(!view.read(cx).state().global_search_open);
        assert_eq!(view.read(cx).state().highlighted_message_id, None);
        assert_eq!(view.read(cx).state().pending_scroll_message_id, None);
        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SelectConversation { conversation_id } if *conversation_id == title_conv_id
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn in_chat_find_auto_expands_and_collapses_matching_tool_output(cx: &mut TestAppContext) {
    use shale_core::{ToolApprovalState, ToolCallOutput, ToolCallRecord};

    let conv = Conversation::new("Tool output find");
    let mut msg = Message::assistant(
        conv.id,
        None,
        shale_core::ProviderKind::Anthropic,
        shale_core::DEFAULT_MODEL_ID,
        "See tool result above.",
        shale_core::MessageStatus::Complete,
    );
    let mut tc = ToolCallRecord::pending("svc", "fetch_health", serde_json::json!({}));
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "connect error: ECONNREFUSED 127.0.0.1:5432".into(),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    });
    let tc_id = tc.id;
    msg.tool_calls.push(tc);
    let tree = ConversationTree::from_messages(conv, vec![msg]).expect("valid tree");

    let mut state = demo_showcase_state();
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state.expanded_tool_outputs.clear();

    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.press(&mod_shortcut("f"), cx);
        let find_input = view.read(cx).in_chat_find_input().clone();
        find_input.update(cx, |s, cx| {
            s.set_value("ECONNREFUSED", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().in_chat_find_matches.len(), 1);
        assert_eq!(window.find("in-chat-find-counter").label(), Some("1 / 1"));
        assert!(view.read(cx).state().expanded_tool_outputs.contains(&tc_id));
        assert!(window.try_find(("mcp-out-scroll", 0usize)).is_some());

        view.update(cx, |root, cx| {
            root.close_in_chat_find(window, cx);
        });
        assert!(!view.read(cx).state().expanded_tool_outputs.contains(&tc_id));
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_paging_sort_grouping_and_expander_flow(cx: &mut TestAppContext) {
    use shale_core::{ConversationId, SearchSort};

    let conv_a = ConversationId::new();
    let make_hit = |conv_id: ConversationId, title: &str, snippet: &str, more: usize| SearchHit {
        conversation_id: conv_id,
        conversation_title: title.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: snippet.to_owned(),
        role: Role::Assistant,
        created_at: chrono::Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: more,
        archived: false,
        folder_id: None,
        tags: Vec::new(),
    };

    let mut state = demo_showcase_state();
    state.search_query = "python".into();
    state.search_hits.clear();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        let win_id = view.read(cx).state().window_id;
        let page1_hits: Vec<SearchHit> = (0..50)
            .map(|i| {
                make_hit(
                    ConversationId::new(),
                    &format!("Chat {i}"),
                    &format!("hit {i}"),
                    0,
                )
            })
            .collect();
        let page2_hit = make_hit(ConversationId::new(), "Chat 50", "page two hit", 0);

        view.update(cx, |v, cx| {
            let _ = v.state_mut().begin_global_search("python".into(), 50);
            let seq = v.state().search_request_seq;
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id: win_id,
                    request_seq: seq,
                    query: "python".into(),
                    hits: page1_hits,
                    elapsed_ms: 4,
                    offset: 0,
                    has_more: true,
                    query_truncated: true,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(
            window.find("global-search-count").label(),
            Some("50+ hits · 4ms")
        );
        assert!(window.try_find("search-truncated-notice").is_some());
        assert!(window.try_find("global-search-load-more").is_some());

        // Clicking Load more emits offset=50 and ignores a stale page-1 response.
        window.click("global-search-load-more", cx);
        window.render_frame(cx);
        let load_more_seq = view.read(cx).state().search_request_seq;
        assert!(view.read(cx).state().search_loading_more);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id: win_id,
                    request_seq: load_more_seq - 1,
                    query: "python".into(),
                    hits: Vec::new(),
                    elapsed_ms: 1,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().search_hits.len(), 50);

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id: win_id,
                    request_seq: load_more_seq,
                    query: "python".into(),
                    hits: vec![page2_hit],
                    elapsed_ms: 6,
                    offset: 50,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().search_hits.len(), 51);
        assert_eq!(
            window.find("global-search-count").label(),
            Some("51 hits · 6ms")
        );
        assert!(window.try_find("global-search-load-more").is_none());
        assert!(window.try_find("search-truncated-notice").is_none());

        // Switch sort to Newest and toggle Group by chat.
        window.click("search-sort-newest", cx);
        window.click("search-group-by-chat", cx);
        window.render_frame(cx);

        let lead = make_hit(conv_a, "Grouped Chat", "lead python hit", 2);
        let child = make_hit(conv_a, "Grouped Chat", "extra python hit", 0);
        let child_id = child.message_id;
        let group_req_seq = view.read(cx).state().search_request_seq;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchResults {
                    window_id: win_id,
                    request_seq: group_req_seq,
                    query: "python".into(),
                    hits: vec![lead.clone()],
                    elapsed_ms: 3,
                    offset: 0,
                    has_more: false,
                    query_truncated: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("global-search-count").label(),
            Some("1 chat · 3ms")
        );
        assert!(window.try_find("search-hit-expand-0").is_some());

        // Expand "+2 more in this chat" without jumping to the conversation.
        window.click("search-hit-expand-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);

        let group_seq = view.read(cx).state().search_group_seq;
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::SearchConversationHits {
                    window_id: win_id,
                    request_seq: group_req_seq,
                    group_seq,
                    conversation_id: conv_a,
                    hits: vec![lead, child],
                    offset: 0,
                    has_more: false,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("search-hit-1").is_some());

        // Selecting down lands on the expanded child hit and Enter jumps to it.
        window.press("down", cx);
        assert_eq!(view.read(cx).state().global_search_selected, 1);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().highlighted_message_id, child_id);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SearchConversations {
            query,
            limit: 50,
            offset: 50,
            ..
        } if query == "python"
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SearchConversations {
            sort: SearchSort::Newest,
            group_by_conversation: true,
            offset: 0,
            ..
        }
    )));
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SearchConversationHits {
            conversation_id,
            offset: 0,
            ..
        } if *conversation_id == conv_a
    )));
}

#[gpui_kit::test]
fn global_search_controls_stay_inside_card_at_1024x700_and_140_zoom(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv_id = shale_core::ConversationId::new();
    state.search_query = "python".into();
    state.global_search_group_by_conversation = true;
    state.search_has_more = true;
    state.search_next_offset = 50;
    state.search_query_truncated = true;
    state.search_results_incomplete = true;
    state.search_hits = (0..10)
        .map(|i| SearchHit {
            conversation_id: if i == 0 {
                conv_id
            } else {
                shale_core::ConversationId::new()
            },
            conversation_title: format!("Compact Zoom Search Result Conversation {i}"),
            message_id: Some(MessageId::new()),
            snippet: format!("Discussing \u{E000}python\u{E001} paging and grouping item {i}"),
            role: if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            created_at: chrono::Utc::now(),
            has_code: i % 3 == 0,
            source: shale_core::SearchHitSource::Content,
            more_in_conversation: if i == 0 { 4 } else { 0 },
            archived: false,
            folder_id: None,
            tags: if i == 0 {
                vec!["w".repeat(48)]
            } else {
                Vec::new()
            },
        })
        .collect();

    let (handle, view, _commands) = mount_window_with_size(cx, state, size(px(1024.), px(700.)));

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.set_ui_font_scale(1.40, cx);
            v.open_global_search(window, cx);
        });
        window.render_frame(cx);
        window.render_frame(cx);

        let slack = px(1.0);
        let card = window.find("global-search-card").bounds();
        assert!(
            card.left() >= -slack
                && card.top() >= -slack
                && card.right() <= px(1024.) + slack
                && card.bottom() <= px(700.) + slack,
            "global-search-card {card:?} escaped 1024x700 viewport at 140% zoom"
        );

        let controls = [
            "search-filter-all",
            "search-filter-user",
            "search-filter-assistant",
            "search-filter-has-code",
            "search-filter-archived",
            "search-filter-folder-0",
            "search-filter-tag-0",
            "search-sort-relevance",
            "search-sort-newest",
            "search-group-by-chat",
            "global-search-count",
            "search-truncated-notice",
            "search-incomplete-notice",
            "global-search-scroll",
            "global-search-load-more",
        ];
        for id in controls {
            let b = window.find(id).bounds();
            assert!(
                b.left() >= card.left() - slack
                    && b.right() <= card.right() + slack
                    && b.top() >= card.top() - slack
                    && b.bottom() <= card.bottom() + slack,
                "{id} {b:?} is clipped by global-search-card {card:?} at 140% zoom"
            );
        }

        let pills = [
            "search-filter-all",
            "search-filter-user",
            "search-filter-assistant",
            "search-filter-has-code",
            "search-filter-archived",
            "search-filter-folder-0",
            "search-filter-tag-0",
            "search-sort-relevance",
            "search-sort-newest",
            "search-group-by-chat",
        ];
        for i in 0..pills.len() {
            for j in (i + 1)..pills.len() {
                let a = window.find(pills[i]).bounds();
                let b = window.find(pills[j]).bounds();
                assert!(
                    !a.intersects(&b),
                    "{} {a:?} overlaps {} {b:?} at 140% zoom",
                    pills[i],
                    pills[j]
                );
            }
        }

        assert!(window.try_find("search-hit-expand-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn global_search_archived_tag_and_nested_folder_pills_badges_and_keyboard_focus(
    cx: &mut TestAppContext,
) {
    use shale_core::{Folder, SearchArchivedScope};

    let f0 = Folder::new("Work", 0);
    let f0_id = f0.id;
    let mut f1 = Folder::new("Backend", 0);
    f1.parent_id = Some(f0_id);
    let mut f2 = Folder::new("SQLite", 0);
    f2.parent_id = Some(f1.id);
    let mut f3 = Folder::new("FTS5", 0);
    f3.parent_id = Some(f2.id);
    let f3_id = f3.id;
    let personal = Folder::new("Personal", 1);
    let personal_id = personal.id;

    let make_hit = |title: &str, archived: bool, folder_id, tags: &[&str]| SearchHit {
        conversation_id: shale_core::ConversationId::new(),
        conversation_title: title.to_owned(),
        message_id: Some(MessageId::new()),
        snippet: format!("\u{E000}index\u{E001} notes in {title}"),
        role: Role::Assistant,
        created_at: chrono::Utc::now(),
        has_code: false,
        source: shale_core::SearchHitSource::Content,
        more_in_conversation: 0,
        archived,
        folder_id,
        tags: tags.iter().map(|s| (*s).to_owned()).collect(),
    };

    let mut state = demo_showcase_state();
    state.folders = vec![f0, f1, f2, f3, personal];
    state.search_query = "index".into();
    state.search_hits = vec![
        make_hit("Deep FTS5 Chat", false, Some(f3_id), &["rust", "sqlite"]),
        make_hit("Archived Vault Chat", true, Some(f3_id), &["rust"]),
        make_hit("Personal Chat", false, Some(personal_id), &["notes"]),
    ];

    let (handle, view, commands) = mount_window(cx, state);
    let search_filters = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| match c {
                AppCommand::SearchConversations {
                    archived,
                    tag,
                    folder_id,
                    ..
                } => Some((*archived, tag.clone(), *folder_id)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| v.open_global_search(window, cx));
        window.render_frame(cx);
        let input_focus = window.focused(cx).expect("search input focused");

        // Default Exclude hides the archived chat; active hits show folder & tag metadata.
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 2);
        assert!(window.try_find(("search-hit-archived", 0usize)).is_none());
        assert!(window.try_find(("search-hit-archived", 1usize)).is_none());
        assert!(window.try_find(("search-hit-folder", 0usize)).is_some());
        assert!(window.try_find(("search-hit-tags", 0usize)).is_some());

        // Pointer click on Archived cycles Exclude -> Include -> Only -> Exclude while keeping input focused.
        window.click("search-filter-archived", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_search_archived,
            SearchArchivedScope::Include
        );
        assert!(
            input_focus.is_focused(window),
            "clicking archived pill must preserve search input focus"
        );
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 3);
        assert!(
            window.try_find(("search-hit-archived", 1usize)).is_some(),
            "archived hit must render Archived badge"
        );

        window.click("search-filter-archived", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_search_archived,
            SearchArchivedScope::Only
        );
        assert!(input_focus.is_focused(window));
        assert_eq!(view.read(cx).state().filtered_search_hits().len(), 1);
        assert!(window.try_find(("search-hit-archived", 0usize)).is_some());

        window.click("search-filter-archived", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_search_archived,
            SearchArchivedScope::Exclude
        );
        assert!(input_focus.is_focused(window));

        // Pointer click on root folder pill ("Work", index 0) matches depth-4 descendant ("FTS5")
        // while excluding "Personal", and preserves input focus.
        window.click("search-filter-folder-0", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_search_folder_filter,
            Some(f0_id)
        );
        assert!(
            input_focus.is_focused(window),
            "clicking folder pill must preserve search input focus"
        );
        let folder_hits = view.read(cx).state().filtered_search_hits();
        assert_eq!(folder_hits.len(), 1);
        assert_eq!(folder_hits[0].conversation_title, "Deep FTS5 Chat");

        // Pointer click on tag pill ("#rust") preserves input focus and emits tag filter.
        // Available active tags are sorted: ["notes", "rust", "sqlite"] -> index 1 is "rust".
        window.click("search-filter-tag-1", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().global_search_tag_filter.as_deref(),
            Some("rust")
        );
        assert!(
            input_focus.is_focused(window),
            "clicking tag pill must preserve search input focus"
        );

        // Keyboard Tab + Enter/Space operates archived, folder, and tag pills without closing overlay.
        tab_to("search-filter-archived", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        assert_eq!(
            view.read(cx).state().global_search_archived,
            SearchArchivedScope::Include
        );

        tab_to("search-filter-folder-0", window, cx);
        window.press("space", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().global_search_open);
        assert_eq!(view.read(cx).state().global_search_folder_filter, None);

        tab_to("search-filter-all", window, cx);
        window.press("enter", cx);
        window.render_frame(cx);
        let st = view.read(cx).state();
        assert!(st.global_search_open);
        assert_eq!(st.global_search_archived, SearchArchivedScope::Exclude);
        assert_eq!(st.global_search_folder_filter, None);
        assert_eq!(st.global_search_tag_filter, None);
    })
    .unwrap();

    let emitted = search_filters();
    assert!(emitted.contains(&(SearchArchivedScope::Include, None, None)));
    assert!(emitted.contains(&(SearchArchivedScope::Only, None, None)));
    assert!(emitted.contains(&(SearchArchivedScope::Exclude, None, Some(f0_id))));
    assert!(emitted.contains(&(
        SearchArchivedScope::Exclude,
        Some("rust".to_owned()),
        Some(f0_id)
    )));
}
