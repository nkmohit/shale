use shale_core::{ProviderConfig, ProviderId};

use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn composer_live_token_estimate_updates_on_typing_and_attachment_removal(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Demo showcase has 1 attachment (`shale_architecture.md`, 14,540 bytes -> 3,642 tokens via estimate_attachment_tokens)
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        let initial_label = window
            .find("composer-token-estimate")
            .label()
            .expect("token estimate visible")
            .to_owned();
        assert_eq!(initial_label, "~3,642 tok");

        // Typing updates the live token count dynamically
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value(
                "Explain how GPUI virtualized SumTree layout works in detail.",
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let typed_label = window
            .find("composer-token-estimate")
            .label()
            .expect("updated token estimate")
            .to_owned();
        assert_ne!(typed_label, initial_label);

        // Removing the attachment chip cleans up the attachment and recalculates tokens
        window.click("remove-att-0", cx);
        assert!(view.read(cx).state().composer_attachments.is_empty());
        let after_remove_label = window
            .find("composer-token-estimate")
            .label()
            .expect("draft-only token estimate")
            .to_owned();
        assert_eq!(after_remove_label, "~12 tok");
        let draft = composer.read(cx).value();
        assert_eq!(shale_core::estimate_tokens(&draft), 12);
    })
    .unwrap();
}

#[gpui_kit::test]
fn inline_slash_command_picker_filters_navigates_and_applies_prompt_or_action(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!view.read(cx).state().slash_menu_open);

        // Typing leading `/` opens the inline floating slash command menu
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("/rev", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("shale-slash-menu").is_some());
        assert!(window.try_find("slash-cmd-0").is_some());

        // Pressing Tab applies `/review` prompt template, opening the inline variable fill bar;
        // pressing Enter inserts the expanded prompt body into the composer.
        window.press("tab", cx);
        assert!(!view.read(cx).state().slash_menu_open);
        window.render_frame(cx);
        assert!(
            window.try_find("shale-prompt-var-bar").is_some(),
            "expected inline template variable fill bar for /review"
        );
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            composer
                .read(cx)
                .value()
                .contains("Perform a rigorous code review"),
            "expected /review template in composer"
        );

        // Typing `/arena` and pressing Enter switches to Arena mode
        composer.update(cx, |s, cx| s.set_value("/arena", window, cx));
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        window.press("enter", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);

        // Return to Chat, open `/` menu and press Escape to dismiss without applying
        window.click("mode-chat", cx);
        composer.update(cx, |s, cx| {
            s.focus(window, cx);
            s.set_value("/", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);
        window.press("down", cx);
        assert_eq!(view.read(cx).state().slash_menu_selected, 1);
        window.press("escape", cx);
        assert!(!view.read(cx).state().slash_menu_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn send_mode_toggle_updates_composer_behavior_and_input_tooltip(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().send_mode,
            shale_ui::SendMode::EnterSends
        );
        assert!(window.try_find("composer-footer-hint").is_none());
        let hint_enter = window
            .find("composer-input-wrap")
            .label()
            .expect("composer tooltip")
            .to_owned();
        assert!(hint_enter.contains("↵ send"));

        // Open Settings -> General and switch to Cmd/Ctrl+Enter sends
        window.click("sidebar-settings", cx);
        window.click("settings-nav-General", cx);
        window.click("send-mode-mod-enter", cx);
        assert_eq!(
            view.read(cx).state().send_mode,
            shale_ui::SendMode::ModEnterSends
        );

        // Return to Chat and verify the input tooltip reflects ModEnterSends
        window.click("mode-chat", cx);
        let hint_mod = window
            .find("composer-input-wrap")
            .label()
            .expect("updated composer tooltip")
            .to_owned();
        assert!(hint_mod.contains("↵ newline"));
        assert_ne!(hint_enter, hint_mod);
    })
    .unwrap();
}

#[gpui_kit::test]
fn empty_state_onboarding_hero_cards_and_concise_composer_preset(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-empty-state").is_some());
        // Concise preset pill avoids ugly mid-word truncation
        assert_eq!(
            window.find("composer-preset-pill").label(),
            // The demo chat has a prompt and a temperature of its own.
            Some("Preset: Systems (changed)")
        );

        // Card 1: Import chats -> Settings -> Data
        window.click("empty-card-import", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Data);

        // Return to Empty Chat, Card 2: Connect local models -> DiscoverLocalRuntimes + Settings -> Providers
        window.click("mode-chat", cx);
        window.click("empty-card-local", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Settings);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Providers);

        // Return to Empty Chat, Card 3: Launch 4-Model Arena -> Arena mode
        window.click("mode-chat", cx);
        window.click("empty-card-arena", cx);
        assert_eq!(view.read(cx).state().mode, AppMode::Arena);
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| matches!(c, AppCommand::DiscoverLocalRuntimes))
    );
}

#[gpui_kit::test]
fn escape_cancels_edit_and_branch_mode_from_composer(cx: &mut TestAppContext) {
    let (handle, view, _commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);

        // Cmd/Ctrl+E enters edit-and-branch mode and focuses the composer with the last user prompt.
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().editing_message_id.is_some());
        assert!(!view.read(cx).composer_input().read(cx).value().is_empty());

        // Pressing Esc cancels edit-and-branch mode and restores the (empty) pre-edit draft.
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert!(view.read(cx).composer_input().read(cx).value().is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn slash_menu_overlay_on_empty_state_does_not_shift_header_or_composer(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    state.inspector_collapsed = false;

    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let header_before = window.find("empty-state-header").bounds();
        let composer_before = window.find("shale-composer-card").bounds();

        let composer_input = view.read(cx).composer_input().clone();
        composer_input.update(cx, |s, cx| {
            s.set_value("/", window, cx);
            s.focus(window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().slash_menu_open = true;
            cx.notify();
        });
        window.render_frame(cx);

        let slash_menu = window.find("shale-slash-menu");
        let header_after = window.find("empty-state-header").bounds();
        let composer_after = window.find("shale-composer-card").bounds();

        let header_before_top: f32 = header_before.top().into();
        let header_after_top: f32 = header_after.top().into();
        let composer_before_top: f32 = composer_before.top().into();
        let composer_after_top: f32 = composer_after.top().into();
        let menu_top: f32 = slash_menu.bounds().top().into();
        let menu_bottom: f32 = slash_menu.bounds().bottom().into();

        assert!(
            (header_before_top - header_after_top).abs() < 0.5,
            "opening slash menu must not push empty-state header up ({header_before_top} -> {header_after_top})"
        );
        assert!(
            (composer_before_top - composer_after_top).abs() < 0.5,
            "opening slash menu must not shift composer ({composer_before_top} -> {composer_after_top})"
        );
        assert!(
            menu_top >= 0.0 && menu_bottom <= composer_after_top + 1.0,
            "slash menu [{menu_top}..{menu_bottom}] should float cleanly above composer top {composer_after_top}"
        );

        // Clicking a slash command in the overlay still applies it and closes the menu.
        window.click("slash-cmd-0", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().slash_menu_open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_at_mention_popover_keyboard_navigation_inserts_chip_and_updates_tokens(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();

    let (handle, view, _commands) = mount_window(cx, state);

    // 1. Typing `@` opens the context mention popover with the 4 categories.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().composer_attachments.is_empty());

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Explain @", window, cx);
            s.set_cursor_position(gpui_kit::component::input::Position::new(0, 9), window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
    })
    .unwrap();

    // 2. Popover is open; typing multi-word `@knowledge sumtree virtual` receives RAG hits
    //    that do NOT contain the contiguous phrase, and stale out-of-order responses are ignored.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().mention_menu_open);
        assert!(
            window.try_find("shale-mention-menu").is_some(),
            "typing @ should open the floating mention popover"
        );

        let composer = view.read(cx).composer_input().clone();
        let draft = "Explain @knowledge sumtree virtual";
        composer.update(cx, |s, cx| {
            s.set_value(draft, window, cx);
            s.set_cursor_position(
                gpui_kit::component::input::Position::new(0, draft.chars().count() as u32),
                window,
                cx,
            );
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
    })
    .unwrap();

    // 2b. Matching query applies hits even though "sumtree virtual" is not a contiguous substring,
    //     and stale out-of-order responses for an older query are ignored.
    cx.update_window(handle.into(), |_, window, cx| {
        let hits = vec![
            shale_core::KnowledgePreviewHit {
                folder_id: "kb-1".into(),
                folder_name: "shale-docs".into(),
                relative_path: "docs/sumtree.md".into(),
                start_line: 10,
                end_line: 24,
                excerpt: "SumTree maintains cumulative row heights in O(log n) time.".into(),
                score: 0.94,
            },
            shale_core::KnowledgePreviewHit {
                folder_id: "kb-1".into(),
                folder_name: "shale-docs".into(),
                relative_path: "docs/rag.md".into(),
                start_line: 1,
                end_line: 18,
                excerpt: "Hybrid BM25 and dense cosine embeddings are fused with RRF.".into(),
                score: 0.89,
            },
        ];

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::KnowledgePreviewResults {
                    query: "sumtree virtual".into(),
                    hits,
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::KnowledgePreviewResults {
                    query: "sum".into(),
                    hits: Vec::new(),
                },
                window,
                cx,
            );
        });
    })
    .unwrap();

    // 3. Down + Enter inserts the second passage as an attachment chip and updates token estimate.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("mention-item-0").is_some());
        assert!(window.try_find("mention-item-1").is_some());

        window.press("down", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().mention_selected, 1);

        window.press("enter", cx);
        window.render_frame(cx);

        let composer = view.read(cx).composer_input().clone();
        assert!(!view.read(cx).state().mention_menu_open);
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        assert_eq!(
            view.read(cx).state().composer_attachments[0].name,
            "docs/rag.md:1-18"
        );
        assert_eq!(composer.read(cx).value().as_ref(), "Explain ");
        let tok_label = window
            .find("composer-token-estimate")
            .label()
            .expect("token estimate updated after mention insert")
            .to_owned();
        assert!(
            tok_label.starts_with('~') && tok_label.ends_with(" tok"),
            "unexpected token estimate label: {tok_label}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_large_paste_collapses_into_snippet_chip_with_expand_and_remove(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Debug this trace:", window, cx);
        });
        window.render_frame(cx);

        let baseline_label = window
            .find("composer-token-estimate")
            .label()
            .expect("baseline token label")
            .to_owned();

        // Paste a 40-line stack trace payload -> collapses into a TextSnippet chip.
        let payload: String = (1..=40)
            .map(|i| format!("frame #{i}: shale_ui::views::composer::render_composer at line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let clip = gpui_kit::ClipboardItem::new_string(payload);
        let consumed = view.update(cx, |v, cx| v.handle_composer_paste(&clip, window, cx));
        assert!(consumed, "40-line paste should be collapsed into a chip");
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        assert_eq!(
            view.read(cx).state().composer_attachments[0].kind,
            shale_core::AttachmentKind::TextSnippet
        );
        assert!(window.try_find("composer-att-0").is_some());
        assert!(window.try_find("expand-att-0").is_some());

        let with_chip_label = window
            .find("composer-token-estimate")
            .label()
            .expect("updated token label")
            .to_owned();
        assert_ne!(with_chip_label, baseline_label);

        // Clicking remove (`×`) restores the baseline token count.
        window.click("remove-att-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().composer_attachments.is_empty());
        let restored_label = window
            .find("composer-token-estimate")
            .label()
            .expect("restored token label")
            .to_owned();
        assert_eq!(restored_label, baseline_label);
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_dropped_png_path_attaches_image_chip_and_submits_with_attachment(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let idle_conv = Conversation::new("Image attachment test");
    state.active_tree = Some(ConversationTree::new(idle_conv));
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Dropping a mocked PNG path emits AppCommand::AttachFiles (zero UI disk I/O).
        let mock_png_path = std::path::PathBuf::from("/tmp/mock-screenshot.png");
        view.update(cx, |v, cx| {
            v.handle_dropped_paths(vec![mock_png_path.clone()], cx);
        });
        window.render_frame(cx);

        let emitted = commands.lock().unwrap();
        assert!(
            emitted.iter().any(|cmd| matches!(
                cmd,
                AppCommand::AttachFiles { paths, .. } if paths == &vec!["/tmp/mock-screenshot.png".to_string()]
            )),
            "dropping a file path must emit AppCommand::AttachFiles, got: {:?}",
            *emitted
        );
        let target = emitted
            .iter()
            .find_map(|cmd| match cmd {
                AppCommand::AttachFiles { target, .. } => Some(*target),
                _ => None,
            })
            .unwrap();
        drop(emitted);

        // 2. Engine responds off-thread with CoreEvent::ContextAttachmentReady -> Image chip appears.
        let png_att = shale_core::Attachment {
            id: shale_core::AttachmentId::new(),
            name: "mock-screenshot.png".into(),
            mime_type: "image/png".into(),
            kind: shale_core::AttachmentKind::Image,
            size_bytes: 1024,
            path: Some("/tmp/mock-screenshot.png".into()),
            data_base64: Some("iVBORw0KGgo=".into()),
            blob_sha256: None,
        };
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ContextAttachmentReady {
                    window_id: v.state().window_id,
                    target: Some(target),
                    attachment: png_att,
                    source_url: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        assert_eq!(
            view.read(cx).state().composer_attachments[0].kind,
            shale_core::AttachmentKind::Image
        );
        assert!(window.try_find("composer-att-0").is_some());
        assert!(window.try_find("composer-image-total").is_some());

        // 3. Submitting the composer emits AppCommand::SendMessage with attachments.len() == 1.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Describe this screenshot", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);

        let sent = commands.lock().unwrap();
        assert!(
            sent.iter().any(|cmd| matches!(
                cmd,
                AppCommand::SendMessage { attachments, .. }
                    if attachments.len() == 1
                        && attachments[0].kind == shale_core::AttachmentKind::Image
            )),
            "expected AppCommand::SendMessage with 1 Image attachment, got: {:?}",
            *sent
        );
        assert!(view.read(cx).state().composer_attachments.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn dropped_folder_is_added_only_after_the_user_confirms_it(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.knowledge_embeddings = shale_core::KnowledgeEmbeddingConfig {
        enabled: true,
        endpoint_url: "https://user:hunter2@embed.example.com/v1".into(),
        model: "embed-model".into(),
    };
    let window_id = state.window_id;
    let (handle, view, commands) = mount_window(cx, state);
    let proposal = |name: &str, file_count| CoreEvent::KnowledgeFolderProposed {
        window_id,
        proposal: shale_core::KnowledgeFolderProposal {
            path: format!("/tmp/{name}"),
            name: name.into(),
            file_count,
            file_limit_reached: false,
        },
    };
    let added = || -> Vec<String> {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|cmd| match cmd {
                AppCommand::AddKnowledgeFolder { path } => Some(path.clone()),
                _ => None,
            })
            .collect()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.handle_dropped_paths(vec!["/tmp/Declined".into(), "/tmp/Accepted".into()], cx);
            v.apply_core_event(proposal("Declined", 1), window, cx);
            v.apply_core_event(proposal("Accepted", 1234), window, cx);
            // A second drop of the same folder must not queue a second prompt.
            v.apply_core_event(proposal("Accepted", 1234), window, cx);
        });
        window.render_frame(cx);
        assert!(added().is_empty(), "nothing may be added before an answer");

        // Declining the first folder shows the second one and adds nothing.
        let label = window
            .find("composer-folder-proposal-question")
            .label()
            .expect("prompt label")
            .to_owned();
        assert!(label.contains("\"Declined\"") && label.contains("1 file will be indexed"));
        window.click("composer-folder-proposal-cancel", cx);
        window.render_frame(cx);
        assert!(added().is_empty());

        let label = window
            .find("composer-folder-proposal-question")
            .label()
            .expect("prompt label")
            .to_owned();
        assert!(label.contains("\"Accepted\"") && label.contains("1,234 files"));
        assert!(label.contains("sent to embed.example.com for embeddings"));
        assert!(!label.contains("hunter2"));

        window.click("composer-folder-proposal-confirm", cx);
        window.render_frame(cx);
        assert_eq!(added(), ["/tmp/Accepted"]);
        assert!(window.try_find("composer-folder-proposal").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn escape_declines_only_the_folder_prompt_on_screen(cx: &mut TestAppContext) {
    let state = demo_showcase_state();
    let window_id = state.window_id;
    let (handle, view, commands) = mount_window(cx, state);
    let proposal = |name: &str| CoreEvent::KnowledgeFolderProposed {
        window_id,
        proposal: shale_core::KnowledgeFolderProposal {
            path: format!("/tmp/{name}"),
            name: name.into(),
            file_count: 2,
            file_limit_reached: false,
        },
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let waiting = |cx: &gpui_kit::App| -> Vec<String> {
            let proposals = &view.read(cx).state().pending_folder_proposals;
            proposals.iter().map(|p| p.name.clone()).collect()
        };

        // Both proposals arrive while the command palette is open.
        view.update(cx, |v, cx| {
            v.open_command_palette(window, cx);
            v.apply_core_event(proposal("First"), window, cx);
            v.apply_core_event(proposal("Second"), window, cx);
        });
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().command_palette_open);
        assert_eq!(
            waiting(cx),
            ["First", "Second"],
            "Escape closed the palette"
        );

        // Settings hides the composer, so Escape there answers nothing.
        view.update(cx, |v, cx| v.set_mode(AppMode::Settings, window, cx));
        window.render_frame(cx);
        assert!(window.try_find("composer-folder-proposal").is_none());
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(waiting(cx), ["First", "Second"], "no prompt was visible");

        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(
            waiting(cx),
            ["Second"],
            "only the visible prompt is declined"
        );
        assert!(window.try_find("composer-folder-proposal").is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-folder-proposal").is_none());
        assert!(
            !commands
                .lock()
                .unwrap()
                .iter()
                .any(|cmd| matches!(cmd, AppCommand::AddKnowledgeFolder { .. })),
            "declined folders must not be added"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_mid_sentence_at_mention_preserves_trailing_text_and_cursor(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Cursor placed right after `@` in `"Explain @ please"` (offset 9).
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Explain @ please", window, cx);
            s.set_cursor_position(gpui_kit::component::input::Position::new(0, 9), window, cx);
            cx.emit(gpui_kit::component::input::InputEvent::Change);
        });
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        assert!(
            view.read(cx).state().mention_menu_open,
            "mid-sentence `@` before trailing text must open mention menu"
        );

        // Pressing Enter selects the first category (`@file `), keeping `" please"` intact
        // and placing the cursor right after `@file `.
        window.press("enter", cx);
        window.render_frame(cx);

        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).value().as_ref(), "Explain @file  please");
        assert_eq!(composer.read(cx).cursor(), "Explain @file ".len());
        assert!(view.read(cx).state().mention_menu_open);
        assert_eq!(
            view.read(cx)
                .state()
                .mention_trigger
                .as_ref()
                .and_then(|t| t.category),
            Some(shale_core::MentionCategory::File)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_paste_raw_respects_focus_and_inserts_at_cursor(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("INSERTED".to_owned()));

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Hello world", window, cx);
        });

        // 1. When composer is NOT focused, PasteRaw must NOT hijack or mutate composer_input.
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.dispatch_action(Box::new(shale_ui::actions::PasteRaw), cx);
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Hello world",
            "PasteRaw must not mutate composer when unfocused"
        );

        // 2. When composer IS focused with cursor at offset 6 ("Hello |world"), PasteRaw inserts there.
        composer.update(cx, |s, cx| {
            s.set_cursor_position(gpui_kit::component::input::Position::new(0, 6), window, cx);
        });
        window.render_frame(cx);
        window.dispatch_action(Box::new(shale_ui::actions::PasteRaw), cx);
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Hello INSERTEDworld",
            "PasteRaw must insert at cursor position"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_clipboard_image_paste_rejects_unsupported_formats_and_accepts_png(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. BMP clipboard image must NOT be mislabeled as image/png.
        let bmp_clip = gpui_kit::ClipboardItem {
            entries: vec![gpui_kit::ClipboardEntry::Image(gpui_kit::Image {
                format: gpui_kit::ImageFormat::Bmp,
                bytes: vec![0x42, 0x4d, 0x00, 0x00],
                id: 1,
            })],
        };
        let consumed = view.update(cx, |v, cx| v.handle_composer_paste(&bmp_clip, window, cx));
        assert!(consumed);
    })
    .unwrap();

    // Conversion to PNG runs in the background, so the malformed bitmap is rejected later.
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(
            view.read(cx).state().composer_attachments.is_empty(),
            "unsupported BMP clipboard image must not be attached as image/png"
        );
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Unsupported Image Format"),
            "unsupported clipboard image should push a non-blocking warning toast"
        );

        // 2. Valid PNG clipboard image is accepted with mime_type image/png.
        let png_clip = gpui_kit::ClipboardItem {
            entries: vec![gpui_kit::ClipboardEntry::Image(gpui_kit::Image {
                format: gpui_kit::ImageFormat::Png,
                bytes: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
                id: 2,
            })],
        };
        let consumed_png = view.update(cx, |v, cx| v.handle_composer_paste(&png_clip, window, cx));
        assert!(consumed_png);
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);
        assert_eq!(
            view.read(cx).state().composer_attachments[0].mime_type,
            "image/png"
        );
    })
    .unwrap();
}

/// Encodes a small image as `format`, as an app would put it on the clipboard.
fn clipboard_image(
    format: gpui_kit::ImageFormat,
    encoding: image::ImageFormat,
) -> gpui_kit::ClipboardEntry {
    let mut bytes = Vec::new();
    image::RgbImage::from_pixel(3, 2, image::Rgb([200, 100, 50]))
        .write_to(&mut std::io::Cursor::new(&mut bytes), encoding)
        .expect("encode test image");
    gpui_kit::ClipboardEntry::Image(gpui_kit::Image {
        format,
        bytes,
        id: 1,
    })
}

/// #550: gpui on Windows reports an Excel or Word copy as text plus a BMP of the same content.
#[gpui_kit::test]
fn composer_paste_inserts_text_when_clipboard_also_holds_a_bitmap(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // The test platform keeps this clipboard in memory.
        cx.write_to_clipboard(gpui_kit::ClipboardItem {
            entries: vec![
                gpui_kit::ClipboardEntry::from("Region\tTotal".to_owned()),
                clipboard_image(gpui_kit::ImageFormat::Bmp, image::ImageFormat::Bmp),
            ],
        });
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        window.render_frame(cx);
        window.dispatch_action(Box::new(gpui_kit::component::input::Paste), cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, _, cx| {
        let view = view.read(cx);
        assert_eq!(
            view.composer_input().read(cx).value().as_ref(),
            "Region\tTotal"
        );
        assert!(view.state().composer_attachments.is_empty());
        assert!(view.state().notifications.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_converts_bmp_and_tiff_pastes_to_png_before_sending(cx: &mut TestAppContext) {
    for (format, encoding) in [
        (gpui_kit::ImageFormat::Bmp, image::ImageFormat::Bmp),
        (gpui_kit::ImageFormat::Tiff, image::ImageFormat::Tiff),
    ] {
        let mut state = demo_showcase_state();
        state.composer_attachments.clear();
        // An idle conversation shows Send; the demo one is streaming and shows Stop.
        state.active_tree = Some(ConversationTree::new(Conversation::new("Paste test")));
        let (handle, view, commands) = mount_window(cx, state);
        let sent = || {
            commands
                .lock()
                .unwrap()
                .iter()
                .filter_map(|command| match command {
                    AppCommand::SendMessage { attachments, .. } => Some(attachments.len()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let item = gpui_kit::ClipboardItem {
                entries: vec![clipboard_image(format, encoding)],
            };
            assert!(view.update(cx, |v, cx| v.handle_composer_paste(&item, window, cx)));
            assert!(
                view.read(cx).state().composer_attachments.is_empty(),
                "conversion must not run on the UI thread"
            );

            // Sending now would leave the image behind for the next message.
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| s.set_value("What is this?", window, cx));
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        assert!(sent().is_empty(), "send must wait for the conversion");
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            let attachments = &view.read(cx).state().composer_attachments;
            assert_eq!(attachments.len(), 1, "{format:?}");
            assert_eq!(attachments[0].mime_type, "image/png");
            assert_eq!(attachments[0].name, "pasted-image-3x2.png");
            assert!(
                attachments[0]
                    .data_base64
                    .as_deref()
                    .is_some_and(|data| data.starts_with("iVBORw0KGgo")),
                "attachment data must carry the PNG signature"
            );
            window.render_frame(cx);
            window.click("composer-send-btn", cx);
        })
        .unwrap();
        assert_eq!(sent(), vec![1]);
    }
}

#[gpui_kit::test]
fn composer_context_gauge_reacts_to_model_switch_and_surfaces_compact_branch_chip(
    cx: &mut TestAppContext,
) {
    let mut state = demo_showcase_state();
    // Add a small 8k local model so switching from the 200k Claude model immediately
    // pushes the active conversation over budget and surfaces the Compact branch chip.
    state.models.push(shale_core::ModelInfo {
        id: "tiny-8k-local".into(),
        provider_kind: ProviderKind::Ollama,
        display_name: "Tiny 8K Local".into(),
        context_window: 8_000,
        max_output_tokens: 2_048,
        supports_vision: Some(false),
        supports_tools: false,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: Some(shale_core::ModelPricing::free()),
    });
    // Populate enough active-path content (~9k tokens) to be healthy on 200k but >100% on 8k.
    if let Some(tree) = state.active_tree.as_mut() {
        let conv_id = tree.conversation().id;
        let leaf = tree.conversation().active_leaf;
        // The showcase reply is still streaming, and a branch cannot be compacted during a reply.
        if let Some(reply) = leaf.and_then(|id| tree.get_mut(id)) {
            reply.status = shale_core::MessageStatus::Complete;
        }
        let big_msg = shale_core::Message::user(
            conv_id,
            leaf,
            "context window stress payload ".repeat(1_800),
        );
        let _ = tree.insert_message(big_msg);
    }
    state.rebuild_active_path_cache();

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // On the default 200k model, gauge is healthy and Compact branch chip is hidden.
        let gauge_label = window
            .find("composer-context-gauge")
            .label()
            .expect("context gauge visible")
            .to_owned();
        assert!(
            gauge_label.contains("healthy"),
            "expected healthy gauge on 200k model, got: {gauge_label}"
        );
        assert!(
            window.try_find("composer-compact-branch-chip").is_none(),
            "compact chip should stay hidden when well under 85%"
        );

        // Clicking the gauge opens the Context Budget Breakdown popover.
        window.click("composer-context-gauge", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("context-budget-popover").is_some(),
            "clicking gauge should open context budget breakdown popover"
        );

        // Switching to the 8k model immediately transitions gauge to critical/over-budget
        // and surfaces the inline Compact branch chip.
        view.update(cx, |v, cx| {
            v.state.select_model(ProviderKind::Ollama, "tiny-8k-local");
            cx.notify();
        });
        window.render_frame(cx);

        let small_gauge_label = window
            .find("composer-context-gauge")
            .label()
            .expect("context gauge visible after model switch")
            .to_owned();
        assert!(
            small_gauge_label.contains("critical"),
            "expected critical/over-budget gauge on 8k model, got: {small_gauge_label}"
        );
        assert!(
            window.try_find("composer-compact-branch-chip").is_some(),
            "Compact branch chip must appear when context fill >= 85%"
        );

        // Clicking the Compact branch chip emits AppCommand::CompactBranch.
        window.click("composer-compact-branch-chip", cx);
        window.render_frame(cx);
    })
    .unwrap();

    let emitted = commands.lock().unwrap();
    assert!(
        emitted
            .iter()
            .any(|cmd| matches!(cmd, AppCommand::CompactBranch { .. })),
        "clicking Compact branch chip must emit AppCommand::CompactBranch"
    );
}

/// Regression test for #484: compacting is unavailable while a reply is streaming.
#[gpui_kit::test]
fn compact_branch_is_not_requested_while_a_reply_is_streaming(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = shale_core::Conversation::new("Streaming Thread");
    let conv_id = conv.id;
    let user = shale_core::Message::user(conv_id, None, "Prompt");
    let reply = shale_core::Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Partial",
        shale_core::MessageStatus::Streaming,
    );
    let reply_id = reply.id;
    state.active_tree = Some(
        shale_core::ConversationTree::from_messages(conv, vec![user, reply]).expect("build tree"),
    );
    state.rebuild_active_path_cache();

    let (handle, view, commands) = mount_window(cx, state);
    let compact_requests = || {
        commands
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| matches!(cmd, AppCommand::CompactBranch { .. }))
            .count()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.render_frame(cx);
        window.dispatch_action(Box::new(shale_ui::actions::CompactActiveBranch), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(compact_requests(), 0);

    cx.update_window(handle.into(), |_, window, cx| {
        assert!(!view.read(cx).state().compaction_in_progress);
        view.update(cx, |v, cx| {
            v.state
                .active_tree
                .as_mut()
                .expect("active tree")
                .get_mut(reply_id)
                .expect("reply")
                .status = shale_core::MessageStatus::Complete;
            v.state.rebuild_active_path_cache();
            cx.notify();
        });
        window.render_frame(cx);
        window.dispatch_action(Box::new(shale_ui::actions::CompactActiveBranch), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(compact_requests(), 1);
}

#[gpui_kit::test]
fn pasted_jpeg_counts_by_its_size_before_it_is_sent(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.composer_attachments.clear();
    state.select_model(ProviderKind::Anthropic, "claude-opus-5-6");
    let (handle, view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // Start of image, then a frame header for 400 x 300 pixels.
        let clip = gpui_kit::ClipboardItem {
            entries: vec![gpui_kit::ClipboardEntry::Image(gpui_kit::Image {
                format: gpui_kit::ImageFormat::Jpeg,
                bytes: b"\xFF\xD8\xFF\xC0\0\x11\x08\x01\x2C\x01\x90".to_vec(),
                id: 1,
            })],
        };
        assert!(view.update(cx, |v, cx| v.handle_composer_paste(&clip, window, cx)));
        let state = view.read(cx).state();
        assert_eq!(
            state.composer_attachments[0].name,
            "pasted-image-400x300.jpg"
        );
        let budget = state.next_turn_context_budget("");
        assert_eq!(budget.breakdown.attachment_tokens, 15 * 11);
    })
    .unwrap();
}

fn edit_test_attachment(name: &str) -> shale_core::Attachment {
    shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: name.into(),
        mime_type: "image/png".into(),
        kind: shale_core::AttachmentKind::Image,
        size_bytes: 4,
        path: None,
        data_base64: Some("iVBORw==".into()),
        blob_sha256: None,
    }
}

/// One-message conversation whose user prompt carries `screenshot.png`.
fn tree_with_image_prompt(prompt: &str) -> (ConversationTree, shale_core::MessageId) {
    let conv = Conversation::new("Edit with image");
    let mut msg = shale_core::Message::user(conv.id, None, prompt);
    msg.attachments = vec![edit_test_attachment("screenshot.png")];
    let msg_id = msg.id;
    let mut tree = ConversationTree::new(conv);
    tree.insert_message(msg).expect("insert user prompt");
    (tree, msg_id)
}

/// Mounts an image prompt with the draft "follow-up idea" plus `draft.png` staged.
fn state_with_draft_attachment(tree: ConversationTree) -> shale_ui::ShaleUiState {
    let mut state = shale_ui::ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    state.composer_attachments = vec![edit_test_attachment("draft.png")];
    state
}

fn composer_snapshot(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> (String, Vec<String>) {
    let view = view.read(cx);
    (
        view.composer_input().read(cx).value().to_string(),
        view.state()
            .composer_attachments
            .iter()
            .map(|a| a.name.clone())
            .collect(),
    )
}

#[gpui_kit::test]
fn edit_and_branch_carries_attachments_and_restores_draft_on_cancel_and_submit(
    cx: &mut TestAppContext,
) {
    let (tree, msg_id) = tree_with_image_prompt("describe this");
    let (handle, view, commands) = mount_window(cx, state_with_draft_attachment(tree));
    let draft = ("follow-up idea".to_owned(), vec!["draft.png".to_owned()]);
    let editing = (
        "describe this".to_owned(),
        vec!["screenshot.png".to_owned()],
    );

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("follow-up idea", window, cx));
        window.render_frame(cx);

        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        assert_eq!(composer_snapshot(&view, cx), editing);

        // Re-entering edit mode must not stash the edit text over the real draft.
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer_snapshot(&view, cx), draft);
        // Typing continues the restored draft instead of landing in front of it.
        assert_eq!(composer.read(cx).cursor(), "follow-up idea".len());

        // The per-message Edit button behaves like the shortcut.
        window.hover(("msg-row", 0usize), cx);
        window.click(("msg-edit-branch", 0usize), cx);
        window.render_frame(cx);
        assert_eq!(composer_snapshot(&view, cx), editing);
        composer.update(cx, |s, cx| s.set_value("describe that", window, cx));
        window.press("enter", cx);
    })
    .unwrap();

    // The composer's Enter event is delivered once the window update above has finished.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer_snapshot(&view, cx), draft);
        let composer = view.read(cx).composer_input().clone();
        assert_eq!(composer.read(cx).cursor(), "follow-up idea".len());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    let sent = cmds
        .iter()
        .find_map(|c| match c {
            AppCommand::EditAndBranch {
                target_message_id,
                new_content,
                attachments,
                ..
            } => Some((*target_message_id, new_content.clone(), attachments.clone())),
            _ => None,
        })
        .expect("EditAndBranch emitted");
    assert_eq!(sent.0, msg_id);
    assert_eq!(sent.1, "describe that");
    assert_eq!(sent.2.len(), 1);
    assert_eq!(sent.2[0].name, "screenshot.png");
}

/// Pastes a bitmap into the composer. Its conversion runs only once the test parks the executor.
fn paste_bitmap(
    view: &Entity<ShaleRootView>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    let item = gpui_kit::ClipboardItem {
        entries: vec![clipboard_image(
            gpui_kit::ImageFormat::Bmp,
            image::ImageFormat::Bmp,
        )],
    };
    assert!(view.update(cx, |v, cx| v.handle_composer_paste(&item, window, cx)));
}

fn toast_titles(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> Vec<String> {
    let notifications = &view.read(cx).state().notifications;
    notifications.iter().map(|n| n.title.clone()).collect()
}

const PASTED_BITMAP: &str = "pasted-image-3x2.png";

/// #550, #769: Edit & Branch sets the draft aside while its image is still being converted.
///
/// The callers are separate tests because mounting twice in one test binds every key twice, and
/// Enter would then submit twice.
fn check_image_pasted_before_an_edit(cx: &mut TestAppContext, send_edit: bool) {
    let (tree, _) = tree_with_image_prompt("describe this");
    let (handle, view, commands) = mount_window(cx, state_with_draft_attachment(tree));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        paste_bitmap(&view, window, cx);
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().editing_message_id.is_some());
        if send_edit {
            // The edit has no image of its own to wait for.
            window.press("enter", cx);
        }
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        if !send_edit {
            assert_eq!(composer_snapshot(&view, cx).1, ["screenshot.png"]);
            window.render_frame(cx);
            window.press("escape", cx);
        }
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(
            composer_snapshot(&view, cx).1,
            ["draft.png", PASTED_BITMAP],
            "send_edit: {send_edit}"
        );
        assert_eq!(toast_titles(&view, cx), Vec::<String>::new());
    })
    .unwrap();

    let sent: Vec<usize> = commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|command| match command {
            AppCommand::EditAndBranch { attachments, .. } => Some(attachments.len()),
            _ => None,
        })
        .collect();
    assert_eq!(sent, if send_edit { vec![1] } else { vec![] });
}

#[gpui_kit::test]
fn image_pasted_before_an_edit_is_in_the_draft_after_cancelling(cx: &mut TestAppContext) {
    check_image_pasted_before_an_edit(cx, false);
}

#[gpui_kit::test]
fn image_pasted_before_an_edit_is_in_the_draft_after_sending(cx: &mut TestAppContext) {
    check_image_pasted_before_an_edit(cx, true);
}

#[gpui_kit::test]
fn image_pasted_during_an_edit_stays_with_the_edit(cx: &mut TestAppContext) {
    let (tree, _) = tree_with_image_prompt("describe this");
    let (handle, view, _) = mount_window(cx, state_with_draft_attachment(tree));

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        paste_bitmap(&view, window, cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(
            composer_snapshot(&view, cx).1,
            ["screenshot.png", PASTED_BITMAP]
        );
        // A second image is still converting when the edit is cancelled.
        paste_bitmap(&view, window, cx);
        window.render_frame(cx);
        window.press("escape", cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert!(toast_titles(&view, cx).is_empty());
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        assert_eq!(composer_snapshot(&view, cx).1, ["draft.png"]);
        assert_eq!(toast_titles(&view, cx), ["Pasted Image Not Attached"]);
        // After the edit, pasting reaches the restored draft again.
        paste_bitmap(&view, window, cx);
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, _, cx| {
        assert_eq!(composer_snapshot(&view, cx).1, ["draft.png", PASTED_BITMAP]);
    })
    .unwrap();
}

/// The draft stays with its chat, while an edit ends with a change of the chat.
#[gpui_kit::test]
fn pasted_image_follows_its_draft_when_the_chat_changes(cx: &mut TestAppContext) {
    for paste_into_edit in [false, true] {
        let (tree, _) = tree_with_image_prompt("describe this");
        let (other_tree, _) = tree_with_image_prompt("other chat");
        let chat = tree.conversation().id;
        let (handle, view, commands) = mount_window(cx, state_with_draft_attachment(tree));

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            if paste_into_edit {
                window.press(&mod_shortcut("e"), cx);
                window.render_frame(cx);
            }
            paste_bitmap(&view, window, cx);
            view.update(cx, |v, cx| {
                let tree = Box::new(other_tree);
                v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, _, cx| {
            // The draft went away with its chat, and the image must not reach the other one.
            assert!(composer_snapshot(&view, cx).1.is_empty());
            let added: Vec<_> = commands
                .lock()
                .unwrap()
                .iter()
                .filter_map(|command| match command {
                    AppCommand::AddDraftAttachment {
                        conversation_id,
                        attachment,
                    } => Some((*conversation_id, attachment.name.clone())),
                    _ => None,
                })
                .collect();
            if paste_into_edit {
                assert!(added.is_empty());
                assert_eq!(toast_titles(&view, cx), ["Pasted Image Not Attached"]);
            } else {
                assert_eq!(added, [(Some(chat), PASTED_BITMAP.to_owned())]);
                assert!(toast_titles(&view, cx).is_empty());
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn pasted_image_is_attached_after_leaving_its_chat_and_coming_back(cx: &mut TestAppContext) {
    let (tree, _) = tree_with_image_prompt("describe this");
    let (other_tree, _) = tree_with_image_prompt("other chat");
    let (handle, view, _) = mount_window(cx, state_with_draft_attachment(tree.clone()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        paste_bitmap(&view, window, cx);
        for tree in [other_tree, tree] {
            view.update(cx, |v, cx| {
                let tree = Box::new(tree);
                v.apply_core_event(CoreEvent::ConversationLoaded { tree }, window, cx);
            });
        }
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, _, cx| {
        assert_eq!(composer_snapshot(&view, cx).1, [PASTED_BITMAP]);
    })
    .unwrap();
}

#[gpui_kit::test]
fn closing_the_window_drops_a_running_image_conversion(cx: &mut TestAppContext) {
    let (tree, _) = tree_with_image_prompt("describe this");
    let (handle, view, _) = mount_window(cx, state_with_draft_attachment(tree));

    cx.update_window(handle.into(), |_, window, cx| {
        paste_bitmap(&view, window, cx);
        window.remove_window();
    })
    .unwrap();
    let weak_view = view.downgrade();
    drop(view);
    cx.run_until_parked();

    assert!(
        weak_view.upgrade().is_none(),
        "the conversion must not keep the closed window's view alive"
    );
}

#[gpui_kit::test]
fn conversation_changes_never_leave_edit_text_in_the_composer(cx: &mut TestAppContext) {
    let (tree, msg_id) = tree_with_image_prompt("describe this");
    let conversation_id = tree.conversation().id;
    let (other_tree, _) = tree_with_image_prompt("other chat");
    let (handle, view, commands) = mount_window(cx, state_with_draft_attachment(tree.clone()));
    let draft = ("follow-up idea".to_owned(), vec!["draft.png".to_owned()]);
    let nothing = (String::new(), Vec::<String>::new());
    // The draft the window last returned to the engine because it left the chat.
    let given_back = || -> (String, Vec<String>) {
        let drained: Vec<AppCommand> = commands.lock().unwrap().drain(..).collect();
        drained
            .into_iter()
            .find_map(|command| match command {
                AppCommand::SaveComposerDraft {
                    conversation_id: Some(id),
                    text,
                    attachments: Some(attachments),
                    closing: true,
                    ..
                } if id == conversation_id => {
                    Some((text, attachments.into_iter().map(|a| a.name).collect()))
                }
                _ => None,
            })
            .expect("the draft is given back")
    };
    let write_draft = |window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        view.update(cx, |v, cx| {
            v.state_mut().composer_attachments = vec![edit_test_attachment("draft.png")];
            let composer = v.composer_input().clone();
            composer.update(cx, |s, cx| s.set_value("follow-up idea", window, cx));
        });
    };

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        write_draft(window, cx);
        let load = |tree: &ConversationTree| CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        };

        // Reloading the same conversation keeps the edit in progress.
        window.press(&mod_shortcut("e"), cx);
        composer.update(cx, |s, cx| s.set_value("half-typed edit", window, cx));
        view.update(cx, |v, cx| v.apply_core_event(load(&tree), window, cx));
        assert_eq!(view.read(cx).state().editing_message_id, Some(msg_id));
        assert_eq!(composer_snapshot(&view, cx).0, "half-typed edit");

        // Another conversation ends the edit. The draft, not the edit text, stays with its chat.
        view.update(cx, |v, cx| {
            v.apply_core_event(load(&other_tree), window, cx);
        });
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer_snapshot(&view, cx), nothing);
        assert_eq!(given_back(), draft);

        // So does deleting the conversation being edited.
        view.update(cx, |v, cx| v.apply_core_event(load(&tree), window, cx));
        write_draft(window, cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        assert_eq!(view.read(cx).state().editing_message_id, Some(msg_id));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationDeleted { conversation_id },
                window,
                cx,
            );
        });
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer_snapshot(&view, cx), nothing);
        assert_eq!(given_back(), draft);

        // And starting a new chat.
        view.update(cx, |v, cx| v.apply_core_event(load(&tree), window, cx));
        write_draft(window, cx);
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        assert_eq!(view.read(cx).state().editing_message_id, Some(msg_id));
        window.press(&mod_shortcut("n"), cx);
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer_snapshot(&view, cx), nothing);
        assert_eq!(given_back(), draft);
    })
    .unwrap();
}

#[gpui_kit::test]
fn deleting_the_edited_chat_from_the_sidebar_empties_the_composer(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("follow-up idea", window, cx));
        window.render_frame(cx);
        window.press(&mod_shortcut("e"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().editing_message_id.is_some());

        window.hover("sidebar-thread-0", cx);
        window.click("sidebar-thread-menu-0", cx);
        window.render_frame(cx);
        window.click("thread-action-delete", cx);
        window.click("delete-confirm-accept", cx);
        window.render_frame(cx);

        assert!(view.read(cx).state().active_tree.is_none());
        assert_eq!(view.read(cx).state().editing_message_id, None);
        // The draft belonged to the deleted chat, so it must not turn up in the next one.
        assert_eq!(composer_snapshot(&view, cx), (String::new(), Vec::new()));
    })
    .unwrap();
}

/// Chat state with one staged PNG and `model-under-test` selected on Ollama, whose catalog
/// entry reports `supports_vision`. `sees-images` is a vision model to switch to.
fn state_with_staged_image(supports_vision: Option<bool>) -> shale_ui::ShaleUiState {
    let model = |id: &str, supports_vision| shale_core::ModelInfo {
        id: id.into(),
        provider_kind: ProviderKind::Ollama,
        display_name: id.into(),
        context_window: 128_000,
        max_output_tokens: 4_096,
        supports_vision,
        supports_tools: false,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: Some(shale_core::ModelPricing::free()),
    };
    let mut state = shale_ui::ShaleUiState::default();
    mark_everything_loaded(&mut state);
    state.active_tree = Some(shale_core::ConversationTree::new(
        shale_core::Conversation::new("Images"),
    ));
    state.models = vec![
        model("model-under-test", supports_vision),
        model("sees-images", Some(true)),
    ];
    state.models_by_provider_id.clear();
    state.select_model(ProviderKind::Ollama, "model-under-test");
    // Only the selected provider's own list says whether its models accept images.
    let provider_id = state.active_provider_id.expect("default Ollama provider");
    state
        .models_by_provider_id
        .insert(provider_id, state.models.clone());
    state.composer_attachments = vec![shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        name: "shot.png".into(),
        mime_type: "image/png".into(),
        kind: shale_core::AttachmentKind::Image,
        size_bytes: 8,
        path: None,
        data_base64: Some("iVBORw0KGgo=".into()),
        blob_sha256: None,
    }];
    state
}

fn sent_attachment_counts(commands: &std::sync::Mutex<Vec<AppCommand>>) -> Vec<usize> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|cmd| match cmd {
            AppCommand::SendMessage { attachments, .. } => Some(attachments.len()),
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn text_only_model_holds_send_with_images_until_they_are_dropped(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_staged_image(Some(false)));
    cx.update_window(handle.into(), |_, window, cx| {
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.set_value("What is this?", window, cx));
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-att-0").label(),
            Some("shot.png (not supported by this model)")
        );
        assert!(
            window
                .try_find("composer-text-only-images-banner")
                .is_none()
        );

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("composer-text-only-images-banner")
                .is_some()
        );
        assert!(sent_attachment_counts(&commands).is_empty());
        assert_eq!(composer.read(cx).value().as_ref(), "What is this?");
        assert_eq!(view.read(cx).state().composer_attachments.len(), 1);

        window.click("composer-images-drop", cx);
        window.render_frame(cx);
        assert_eq!(sent_attachment_counts(&commands), [0]);
        assert!(view.read(cx).state().composer_attachments.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn held_image_send_goes_through_after_switching_to_a_vision_model(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_staged_image(Some(false)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        window.click("composer-images-switch-model", cx);
        window.render_frame(cx);

        // Only the vision model carries the badge in the picker.
        let options = view.read(cx).state().model_picker_options();
        assert_eq!(options.len(), 2);
        for (idx, option) in options.iter().enumerate() {
            assert_eq!(
                window
                    .try_find(format!("model-picker-vision-{idx}"))
                    .is_some(),
                option.model_id == "sees-images"
            );
        }
        let vision_idx = options
            .iter()
            .position(|o| o.model_id == "sees-images")
            .unwrap();
        window.click(format!("model-picker-option-{vision_idx}"), cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("composer-text-only-images-banner")
                .is_none()
        );
        assert_eq!(window.find("composer-att-0").label(), Some("shot.png"));

        window.click("composer-send-btn", cx);
        assert_eq!(sent_attachment_counts(&commands), [1]);
    })
    .unwrap();
}

#[gpui_kit::test]
fn unknown_vision_support_never_blocks_images(cx: &mut TestAppContext) {
    let (handle, _view, commands) = mount_window(cx, state_with_staged_image(None));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("composer-att-0").label(), Some("shot.png"));
        window.click("composer-send-btn", cx);
        assert_eq!(sent_attachment_counts(&commands), [1]);
    })
    .unwrap();
}

#[gpui_kit::test]
fn removing_the_last_image_ends_the_held_send(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, state_with_staged_image(Some(false)));
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        let image = view.read(cx).state().composer_attachments[0].clone();
        window.click("remove-att-0", cx);
        assert!(!view.read(cx).state().pending_text_only_images_confirm);

        // Another image only shows the chip warning until the next send.
        view.update(cx, |view, cx| {
            view.state_mut().composer_attachments.push(image);
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("composer-text-only-images-banner")
                .is_none()
        );
        assert!(sent_attachment_counts(&commands).is_empty());
    })
    .unwrap();
}

/// State after a restart: two OpenAI-compatible providers and no loaded model list.
fn state_with_two_providers(model_id: &str) -> (shale_ui::ShaleUiState, [ProviderId; 2]) {
    let mut state = state_with_staged_image(None);
    let providers = [(); 2].map(|()| ProviderConfig::for_kind(ProviderKind::OpenAiCompatible));
    let ids = [providers[0].id, providers[1].id];
    state.models.clear();
    state.providers = providers.to_vec();
    state.select_model_with_provider(Some(ids[0]), ProviderKind::OpenAiCompatible, model_id);
    (state, ids)
}

#[gpui_kit::test]
fn known_text_only_model_holds_images_before_any_list_is_loaded(cx: &mut TestAppContext) {
    let (state, _) = state_with_two_providers("deepseek-chat");
    let (handle, _view, commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert!(
            window
                .try_find("composer-text-only-images-banner")
                .is_some()
        );
        assert!(sent_attachment_counts(&commands).is_empty());
    })
    .unwrap();
}

#[test]
fn image_support_comes_only_from_the_selected_provider() {
    let (mut state, [selected, other]) = state_with_two_providers("team-model");
    let list = |supports_vision| {
        vec![shale_core::ModelInfo {
            id: "team-model".into(),
            provider_kind: ProviderKind::OpenAiCompatible,
            display_name: "team-model".into(),
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_vision,
            supports_tools: false,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }]
    };
    let saved = |provider_id| CoreEvent::ModelVisionSupportLoaded {
        support: [(provider_id, [("team-model".to_owned(), false)].into())].into(),
    };

    // Neither a list nor a saved answer of the other provider counts.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(other),
        provider: ProviderKind::OpenAiCompatible,
        models: list(Some(false)),
    });
    let _ = state.apply_core_event(saved(other));
    assert_eq!(state.active_model_vision_support(), None);
    assert!(!state.staged_images_unsupported());

    let _ = state.apply_core_event(saved(selected));
    assert!(state.staged_images_unsupported());

    // A new list replaces the saved answers, even if it no longer says anything about images.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(selected),
        provider: ProviderKind::OpenAiCompatible,
        models: list(None),
    });
    assert_eq!(state.active_model_vision_support(), None);
    let _ = state.apply_core_event(saved(selected));

    // A list loaded in this session is newer than the saved answer.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(selected),
        provider: ProviderKind::OpenAiCompatible,
        models: list(Some(true)),
    });
    assert!(!state.staged_images_unsupported());

    // Imported images carry no data and are never sent, so they hold nothing back.
    let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
        provider_id: Some(selected),
        provider: ProviderKind::OpenAiCompatible,
        models: list(Some(false)),
    });
    assert!(state.staged_images_unsupported());
    state.composer_attachments[0].data_base64 = None;
    assert!(!state.staged_images_unsupported());
}

#[gpui_kit::test]
fn issue_460_knowledge_pill_changes_only_the_open_conversation(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    let (conv_id, folder_id) = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("composer-knowledge-0", cx);
            let state = view.read(cx).state();
            let folder = &state.knowledge_folders[0];
            assert!(folder.enabled, "the folder default must not change");
            assert!(!state.is_knowledge_folder_active(folder));
            assert!(!state.uses_knowledge());
            let ids = (state.active_conversation_id().unwrap(), folder.id.clone());

            // Another conversation still uses the folder.
            let other = shale_core::ConversationTree::new(shale_core::Conversation::new("Other"));
            view.update(cx, |v, cx| {
                v.state_mut()
                    .apply_core_event(CoreEvent::ConversationLoaded {
                        tree: Box::new(other),
                    });
                cx.notify();
            });
            assert!(view.read(cx).state().uses_knowledge());
            ids
        })
        .unwrap();

    let cmds = commands.lock().unwrap();
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::SetConversationKnowledgeFolder { conversation_id, folder_id: fid, enabled: Some(false) }
            if *conversation_id == conv_id && *fid == folder_id
    )));
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, AppCommand::ToggleKnowledgeFolder { .. }))
    );
}

#[gpui_kit::test]
fn issue_460_folder_mention_changes_only_the_open_conversation(cx: &mut TestAppContext) {
    // Knowledge RAG off, one folder on by default and one off by default.
    let mut state = demo_showcase_state();
    state.notifications.clear();
    state.knowledge_rag_enabled = false;
    let mut off_by_default = state.knowledge_folders[0].clone();
    off_by_default.id = "private".into();
    off_by_default.name = "private".into();
    off_by_default.enabled = false;
    state.knowledge_folders.push(off_by_default);
    let defaults: Vec<bool> = state.knowledge_folders.iter().map(|f| f.enabled).collect();
    let conv_id = state.active_conversation_id().unwrap();
    // Another chat with its own choice, which must survive too.
    let chosen = shale_core::ConversationTree::new(shale_core::Conversation::new("Chosen"));
    let chosen_choices = std::collections::HashMap::from([("private".to_owned(), false)]);
    state
        .conversation_knowledge_overrides
        .insert(chosen.conversation().id, chosen_choices.clone());
    let (handle, view, commands) = mount_window(cx, state);

    for folder_name in ["docs", "private"] {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let draft = format!("@folder {folder_name}");
            let composer = view.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value(draft.clone(), window, cx);
                s.set_cursor_position(
                    gpui_kit::component::input::Position::new(0, draft.chars().count() as u32),
                    window,
                    cx,
                );
                cx.emit(gpui_kit::component::input::InputEvent::Change);
            });
        })
        .unwrap();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(view.read(cx).state().mention_menu_open);
            window.press("enter", cx);
            window.render_frame(cx);
        })
        .unwrap();
    }

    cx.update_window(handle.into(), |_, _, cx| {
        let state = view.read(cx).state();
        assert!(!state.knowledge_rag_enabled, "the setting is for all chats");
        assert!(!state.uses_knowledge());
        assert!(
            state
                .notifications
                .iter()
                .any(|n| n.title == "Local Knowledge Is Off"),
            "the user must learn why the folder is not searched"
        );
        assert_eq!(state.active_knowledge_folders().count(), 2);

        view.update(cx, |v, _| {
            let state = v.state_mut();
            let now: Vec<bool> = state.knowledge_folders.iter().map(|f| f.enabled).collect();
            assert_eq!(now, defaults, "the defaults must not change");
            assert_eq!(
                state.conversation_knowledge_overrides[&chosen.conversation().id],
                chosen_choices
            );
            let untouched =
                shale_core::ConversationTree::new(shale_core::Conversation::new("Untouched"));
            for other in [untouched, chosen] {
                state.apply_core_event(CoreEvent::ConversationLoaded {
                    tree: Box::new(other),
                });
                assert!(!state.uses_knowledge());
                // Even when the user turns Knowledge RAG on later.
                let active: Vec<_> = state
                    .active_knowledge_folders()
                    .map(|f| f.name.clone())
                    .collect();
                assert_eq!(active, ["docs"]);
            }
        });
    })
    .unwrap();

    let commands = commands.lock().unwrap();
    let choices: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::SetConversationKnowledgeFolder {
                conversation_id,
                folder_id,
                enabled,
            } => Some((*conversation_id, folder_id.as_str(), *enabled)),
            _ => None,
        })
        .collect();
    assert_eq!(
        choices,
        [
            (conv_id, "demo-docs", None),
            (conv_id, "private", Some(true))
        ]
    );
    assert!(!commands.iter().any(|c| matches!(
        c,
        AppCommand::ToggleKnowledgeFolder { .. } | AppCommand::SavePreferences { .. }
    )));
}

#[gpui_kit::test]
fn issue_460_rag_button_shows_the_setting_when_no_folder_is_on(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let folder_id = state.knowledge_folders[0].id.clone();
    let _ = state.set_knowledge_folder_active(&folder_id, false);
    let (handle, _view, _commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-knowledge-toggle").label(),
            Some("Local knowledge enabled, no folder on in this chat")
        );
        window.click("composer-knowledge-toggle", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-knowledge-toggle").label(),
            Some("Local knowledge disabled")
        );
    })
    .unwrap();
}

#[test]
fn issue_460_turning_a_folder_off_is_always_stored_and_only_on_can_follow_the_default() {
    let mut state = demo_showcase_state();
    let folder_id = state.knowledge_folders[0].id.clone();
    let choose = |state: &mut shale_ui::ShaleUiState, default_enabled, enabled| {
        state.knowledge_folders[0].enabled = default_enabled;
        let command = state.set_knowledge_folder_active(&folder_id, enabled);
        assert_eq!(
            state.is_knowledge_folder_active(&state.knowledge_folders[0]),
            enabled
        );
        match command {
            Some(AppCommand::SetConversationKnowledgeFolder { enabled, .. }) => enabled,
            other => panic!("expected a folder choice, got {other:?}"),
        }
    };
    assert_eq!(choose(&mut state, true, false), Some(false));
    assert_eq!(choose(&mut state, true, true), None);
    assert_eq!(choose(&mut state, false, true), Some(true));
    // The stored default can still be "on" here, so "off" must be explicit.
    assert_eq!(choose(&mut state, false, false), Some(false));
}

#[gpui_kit::test]
fn issue_460_new_chat_folder_choice_is_persisted_before_its_first_message(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.active_tree = None;
    state.composer_attachments.clear();
    let mut second_folder = state.knowledge_folders[0].clone();
    second_folder.id = "second".into();
    state.knowledge_folders.push(second_folder);
    let off_folder = state.knowledge_folders[0].id.clone();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-knowledge-0", cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Hello", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        let request_id = commands.lock().unwrap().iter().find_map(|c| match c {
            AppCommand::StartConversation { request_id, .. } => *request_id,
            _ => None,
        });
        let created = shale_core::ConversationTree::new(shale_core::Conversation::new("New"));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationCreated {
                    request_id,
                    tree: Box::new(created),
                },
                window,
                cx,
            );
        });
        let state = view.read(cx).state();
        assert!(!state.is_knowledge_folder_active(&state.knowledge_folders[0]));
        assert!(state.draft_knowledge_overrides.is_empty());
    })
    .unwrap();

    let cmds = commands.lock().unwrap();
    // The engine saves the choice between creating the chat and sending the message.
    assert!(cmds.iter().any(|c| matches!(
        c,
        AppCommand::StartConversation { knowledge_overrides, .. }
            if knowledge_overrides.get(&off_folder) == Some(&false)
    )));
}

#[gpui_kit::test]
fn composer_toolbar_controls_do_not_clip_at_900x600_across_scales_and_large_threads(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let assert_toolbar_in_bounds = |window: &gpui_kit::Window,
                                    control_ids: &[&'static str],
                                    vw: f32,
                                    vh: f32,
                                    ctx_label: &str| {
        let composer = window.find("shale-composer").bounds();
        let card = window.find("shale-composer-card").bounds();
        let toolbar = window.find("composer-toolbar").bounds();

        let composer_top: f32 = composer.top().into();
        let composer_bottom: f32 = composer.bottom().into();
        let card_left: f32 = card.left().into();
        let card_right: f32 = card.right().into();
        let card_top: f32 = card.top().into();
        let card_bottom: f32 = card.bottom().into();
        let toolbar_left: f32 = toolbar.left().into();
        let toolbar_right: f32 = toolbar.right().into();
        let toolbar_top: f32 = toolbar.top().into();
        let toolbar_bottom: f32 = toolbar.bottom().into();

        assert!(
            composer_top >= 0.0 && composer_bottom <= vh + 0.5,
            "{ctx_label}: composer [{composer_top}..{composer_bottom}] exceeds viewport height {vh}"
        );
        assert!(
            card_left >= 0.0 && card_right <= vw + 0.5 && card_bottom <= vh + 0.5,
            "{ctx_label}: composer card ({card_left}, {card_top})..({card_right}, {card_bottom}) exceeds {vw}x{vh}"
        );
        assert!(
            toolbar_left >= card_left - 0.5
                && toolbar_right <= card_right + 0.5
                && toolbar_top >= card_top - 0.5
                && toolbar_bottom <= card_bottom + 0.5,
            "{ctx_label}: composer toolbar ({toolbar_left}, {toolbar_top})..({toolbar_right}, {toolbar_bottom}) escapes composer card ({card_left}, {card_top})..({card_right}, {card_bottom})"
        );

        let mut rects: Vec<(&str, f32, f32, f32, f32)> = Vec::with_capacity(control_ids.len());
        for &id in control_ids {
            let b = window
                .try_find(id)
                .unwrap_or_else(|| panic!("{ctx_label}: expected `{id}` to be rendered"))
                .bounds();
            let left: f32 = b.left().into();
            let top: f32 = b.top().into();
            let right: f32 = b.right().into();
            let bottom: f32 = b.bottom().into();
            let width: f32 = b.size.width.into();
            let height: f32 = b.size.height.into();

            assert!(
                width > 0.5 && height > 0.5,
                "{ctx_label}: `{id}` has non-positive size ({width}x{height})"
            );
            assert!(
                left >= toolbar_left - 0.5
                    && right <= toolbar_right + 0.5
                    && top >= toolbar_top - 0.5
                    && bottom <= toolbar_bottom + 0.5,
                "{ctx_label}: `{id}` bounds ({left}, {top})..({right}, {bottom}) escape toolbar ({toolbar_left}, {toolbar_top})..({toolbar_right}, {toolbar_bottom})"
            );
            assert!(
                left >= 0.0 && right <= vw + 0.5 && top >= 0.0 && bottom <= vh + 0.5,
                "{ctx_label}: `{id}` bounds ({left}, {top})..({right}, {bottom}) escape window {vw}x{vh}"
            );
            rects.push((id, left, top, right, bottom));
        }

        // Send button must remain anchored to the right edge of the composer card even when wrapped.
        if let Some((_, _, _, send_right, _)) =
            rects.iter().find(|(id, ..)| *id == "composer-send-btn")
        {
            assert!(
                card_right - send_right <= 24.0,
                "{ctx_label}: send button right edge {send_right} drifted away from composer card right edge {card_right}"
            );
        }

        // No two peer toolbar controls may overlap each other.
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let (id_a, al, at, ar, ab) = rects[i];
                let (id_b, bl, bt, br, bb) = rects[j];
                let overlaps_x = al < br - 0.5 && bl < ar - 0.5;
                let overlaps_y = at < bb - 0.5 && bt < ab - 0.5;
                assert!(
                    !(overlaps_x && overlaps_y),
                    "{ctx_label}: `{id_a}` ({al}, {at})..({ar}, {ab}) overlaps `{id_b}` ({bl}, {bt})..({br}, {bb})"
                );
            }
        }

        // The RAG text label inside composer-knowledge-toggle must remain visible and contained.
        let rag_chip = window.find("composer-knowledge-toggle").bounds();
        let rag_label = window
            .try_find("composer-knowledge-toggle-label")
            .unwrap_or_else(|| {
                panic!("{ctx_label}: expected RAG label inside composer-knowledge-toggle")
            })
            .bounds();
        let rl_w: f32 = rag_label.size.width.into();
        let rl_h: f32 = rag_label.size.height.into();
        assert!(
            rl_w > 0.5 && rl_h > 0.5,
            "{ctx_label}: RAG label has non-positive size ({rl_w}x{rl_h})"
        );
        let rl_left: f32 = rag_label.left().into();
        let rl_right: f32 = rag_label.right().into();
        let chip_left: f32 = rag_chip.left().into();
        let chip_right: f32 = rag_chip.right().into();
        assert!(
            rl_left >= chip_left - 0.5 && rl_right <= chip_right + 0.5,
            "{ctx_label}: RAG label [{rl_left}..{rl_right}] escapes RAG chip [{chip_left}..{chip_right}]"
        );
    };

    // Part 1: demo_showcase_state() at 900x600 with sidebar open, attachment, knowledge folder & MCP tools,
    // comparing 100% and 140% font scale (and even with Inspector manually toggled open).
    let mut demo = demo_showcase_state();
    demo.sidebar_collapsed = false;
    assert!(!demo.composer_attachments.is_empty());
    assert!(!demo.knowledge_folders.is_empty());
    assert!(demo.connected_mcp_tool_count() > 0);
    // Mark demo messages complete so composer-send-btn is rendered alongside all controls.
    if let Some(tree) = demo.active_tree.as_mut()
        && let Some(leaf) = tree.conversation().active_leaf
        && let Some(msg) = tree.get_mut(leaf)
    {
        msg.status = MessageStatus::Complete;
    }

    let cb_demo: CommandCallback = Arc::new(|_| {});
    let mut demo_view_slot = None;
    let demo_handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(demo, cb_demo, window, cx));
        demo_view_slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let demo_view = demo_view_slot.expect("demo root view mounted");

    let demo_controls = [
        "composer-attach-btn",
        "composer-model-picker",
        "composer-preset-pill",
        "composer-mcp-toggle",
        "composer-knowledge-toggle",
        "composer-context-gauge",
        "composer-token-estimate",
        "composer-send-btn",
    ];

    cx.update_window(demo_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            !demo_view.read(cx).state().sidebar_collapsed,
            "sidebar must be open at 900x600"
        );
        assert_toolbar_in_bounds(window, &demo_controls, 900.0, 600.0, "demo 900x600 @ 100%");

        // Scale UI font to 140% and verify every control stays strictly in bounds and reachable.
        demo_view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);
        assert_toolbar_in_bounds(window, &demo_controls, 900.0, 600.0, "demo 900x600 @ 140%");

        // Even if the user manually opens Inspector at 900x600 @ 140%, no toolbar control clips.
        window.click("toggle-inspector", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-inspector").is_some());
        assert_toolbar_in_bounds(
            window,
            &demo_controls,
            900.0,
            600.0,
            "demo 900x600 @ 140% + inspector open",
        );
        window.click("toggle-inspector", cx);
        window.render_frame(cx);

        // Verify keyboard focusability and live click reachability at 140%.
        for id in [
            "composer-attach-btn",
            "composer-model-picker",
            "composer-preset-pill",
            "composer-mcp-toggle",
            "composer-knowledge-toggle",
            "composer-context-gauge",
            "composer-send-btn",
        ] {
            assert!(
                window.find(id).focused().is_some(),
                "demo 900x600 @ 140%: `{id}` must expose a keyboard focus handle"
            );
        }

        assert!(demo_view.read(cx).state().connected_mcp_tool_count() > 0);
        window.click("composer-mcp-toggle", cx);
        window.render_frame(cx);
        assert_eq!(demo_view.read(cx).state().connected_mcp_tool_count(), 0);

        assert!(demo_view.read(cx).state().knowledge_rag_enabled);
        window.click("composer-knowledge-toggle", cx);
        window.render_frame(cx);
        assert!(!demo_view.read(cx).state().knowledge_rag_enabled);
    })
    .unwrap();

    // Part 2: benchmark_10k_state() at 900x600 with sidebar open, 140% font scale, active knowledge
    // folder and active MCP tools so both the context meter and Compact branch chip are visible.
    let template = demo_showcase_state();
    let mut bench = benchmark_10k_state();
    bench.sidebar_collapsed = false;
    mark_everything_loaded(&mut bench);
    bench.knowledge_folders = template.knowledge_folders;
    bench.knowledge_rag_enabled = true;
    bench.mcp_servers = template.mcp_servers;
    bench.mcp_tools = template.mcp_tools;
    bench.models = template.models;
    bench.rebuild_active_path_cache();

    let captured_bench: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_bench = captured_bench.clone();
    let cb_bench: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink_bench.lock() {
            guard.push(cmd);
        }
    });
    let mut bench_view_slot = None;
    let bench_handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(bench, cb_bench, window, cx));
        bench_view_slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let bench_view = bench_view_slot.expect("bench root view mounted");

    let bench_controls = [
        "composer-attach-btn",
        "composer-model-picker",
        "composer-preset-pill",
        "composer-mcp-toggle",
        "composer-knowledge-toggle",
        "composer-compact-branch-chip",
        "composer-context-gauge",
        "composer-send-btn",
    ];

    cx.update_window(bench_handle.into(), |_, window, cx| {
        bench_view.update(cx, |v, cx| v.set_ui_font_scale(1.40, cx));
        window.render_frame(cx);

        assert!(
            window.try_find("composer-compact-branch-chip").is_some(),
            "benchmark_10k_state must display Compact branch chip"
        );
        assert_toolbar_in_bounds(
            window,
            &bench_controls,
            900.0,
            600.0,
            "benchmark_10k 900x600 @ 140%",
        );

        // Verify Compact branch, MCP, and RAG chips remain clickable at 900x600 @ 140%.
        window.click("composer-mcp-toggle", cx);
        window.click("composer-knowledge-toggle", cx);
        window.click("composer-compact-branch-chip", cx);
        window.render_frame(cx);
        assert_eq!(bench_view.read(cx).state().connected_mcp_tool_count(), 0);
        assert!(!bench_view.read(cx).state().knowledge_rag_enabled);
    })
    .unwrap();

    let emitted = captured_bench.lock().unwrap();
    assert!(
        emitted
            .iter()
            .any(|cmd| matches!(cmd, AppCommand::CompactBranch { .. })),
        "clicking Compact branch chip at 900x600 @ 140% must emit AppCommand::CompactBranch"
    );
}

#[gpui_kit::test]
fn dropped_file_is_attached_only_to_the_window_that_received_it(cx: &mut TestAppContext) {
    let new_window_state = |title: &str| {
        let mut state = demo_showcase_state();
        state.composer_attachments.clear();
        state.notifications.clear();
        state.multi_window_scoped = true;
        state.active_tree = Some(ConversationTree::new(Conversation::new(title)));
        state
    };
    let (handle_a, view_a, commands_a) = mount_window(cx, new_window_state("Window A"));
    let (handle_b, view_b, commands_b) = mount_window(cx, new_window_state("Window B"));

    // Drop a file onto window B and read the window id its command carries.
    cx.update_window(handle_b.into(), |_, window, cx| {
        window.render_frame(cx);
        view_b.update(cx, |v, cx| {
            v.handle_dropped_paths(vec![std::path::PathBuf::from("notes.md")], cx);
        });
    })
    .unwrap();
    let origin = commands_b
        .lock()
        .unwrap()
        .iter()
        .find_map(|cmd| match cmd {
            AppCommand::AttachFiles { target, .. } => Some(*target),
            _ => None,
        })
        .expect("window B must emit AttachFiles");

    // The engine broadcasts every result to both windows.
    let events = [
        CoreEvent::ContextAttachmentReady {
            window_id: origin.window_id,
            target: Some(origin),
            attachment: shale_core::Attachment {
                id: shale_core::AttachmentId::new(),
                name: "notes.md".into(),
                mime_type: "text/markdown".into(),
                kind: shale_core::AttachmentKind::File,
                size_bytes: 5,
                path: Some("notes.md".into()),
                data_base64: Some("bm90ZXM=".into()),
                blob_sha256: None,
            },
            source_url: None,
        },
        CoreEvent::ContextAttachmentFailed {
            window_id: origin.window_id,
            label: "blob.bin".into(),
            error: "unsupported binary file".into(),
            source_url: None,
        },
    ];
    for (handle, view) in [(handle_a, &view_a), (handle_b, &view_b)] {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                for event in events.clone() {
                    v.apply_core_event(event, window, cx);
                }
            });
            window.render_frame(cx);
        })
        .unwrap();
    }

    cx.update_window(handle_b.into(), |_, window, cx| {
        assert!(window.try_find("composer-att-0").is_some());
        let state = view_b.read(cx).state();
        assert_eq!(state.composer_attachments.len(), 1);
        assert_eq!(state.notifications.len(), 1);
        assert_eq!(state.notifications[0].title, "Attachment Skipped");
        assert_eq!(
            state.notifications[0].message,
            "blob.bin: unsupported binary file"
        );
    })
    .unwrap();

    // Window A shows neither the chip nor the toast, and sends without the file.
    cx.update_window(handle_a.into(), |_, window, cx| {
        assert!(window.try_find("composer-att-0").is_none());
        assert!(view_a.read(cx).state().composer_attachments.is_empty());
        assert!(view_a.read(cx).state().notifications.is_empty());

        let composer = view_a.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Unrelated question", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        let sent = commands_a.lock().unwrap();
        let attachments = sent
            .iter()
            .find_map(|cmd| match cmd {
                AppCommand::SendMessage { attachments, .. } => Some(attachments.len()),
                _ => None,
            })
            .expect("window A must emit SendMessage");
        assert_eq!(attachments, 0);
    })
    .unwrap();
}
