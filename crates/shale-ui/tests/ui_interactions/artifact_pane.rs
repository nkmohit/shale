use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn artifact_pane_open_auto_collapse_diff_modes_quote_and_esc_close(cx: &mut TestAppContext) {
    // Build a multi-turn conversation with v1 and v2 of `src/main.rs` plus a Mermaid diagram.
    let mut tree = ConversationTree::new(Conversation::new("Artifact Review"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Write initial main.rs"))
        .expect("u1");
    let a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "Here is v1:\n```rust:src/main.rs\nfn main() {\n    println!(\"hello v1\");\n}\n```",
            MessageStatus::Complete,
        ))
        .expect("a1");
    let u2 = tree
        .insert_message(Message::user(
            conv_id,
            Some(a1),
            "Update to v2 and add diagram",
        ))
        .expect("u2");
    let a2 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "Updated v2:\n```rust:src/main.rs\nfn main() {\n    println!(\"hello v2\");\n    println!(\"extra line\");\n}\n```\n\n```mermaid\nflowchart LR\n  A[Input] --> B[Output]\n```",
            MessageStatus::Complete,
        ))
        .expect("a2");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    state.inspector_collapsed = false;
    state.inspector_user_pinned_open = true;

    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let captured: Arc<Mutex<Vec<AppCommand>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let cb: CommandCallback = Arc::new(move |cmd| {
        if let Ok(mut guard) = sink.lock() {
            guard.push(cmd);
        }
    });

    // Mount at 1024x700 to verify narrow-viewport Inspector auto-collapse and zero overflow.
    let mut content = None;
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("shale-artifact-pane").is_none(),
            "artifact pane starts closed"
        );
        assert!(
            !view.read(cx).state().inspector_collapsed,
            "inspector starts open before opening artifact pane"
        );

        // 1. Click the artifact pill on assistant message a2 to open the Artifact Pane.
        let pill_id = gpui_kit::SharedString::from(format!("artifact-pill-{}-0", a2.as_uuid()));
        assert!(
            window.try_find(pill_id.clone()).is_some(),
            "assistant message should render clickable artifact pill {pill_id}"
        );
        window.click(pill_id, cx);
        window.render_frame(cx);

        let pane_snap = window
            .try_find("shale-artifact-pane")
            .expect("artifact pane must render after clicking artifact pill");
        assert!(
            view.read(cx).state().inspector_collapsed,
            "opening artifact pane at 1024x700 must auto-collapse Inspector"
        );
        assert!(
            view.read(cx).state().artifact_pane.restore_inspector_on_close,
            "restore_inspector_on_close should be armed"
        );
        assert!(
            f32::from(pane_snap.bounds().right()) <= 1024.5,
            "artifact pane must not overflow 1024px viewport, right={:?}",
            pane_snap.bounds().right()
        );
        assert!(
            window.try_find("artifact-code-view").is_some(),
            "Code view should be active by default for Rust source"
        );

        // 2. Switch cleanly between Code, Unified Diff (Diff vs v1), and Split Diff.
        window.click("artifact-mode-unified-diff", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::UnifiedDiff
        );
        assert!(
            window.try_find("artifact-diff-unified").is_some(),
            "Unified diff view must render"
        );

        window.click("artifact-mode-split-diff", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::SplitDiff
        );
        assert!(
            window.try_find("artifact-diff-split").is_some(),
            "Split diff view must render"
        );

        // 3. Switch back to Code, select line 2, and click Ask about selection.
        window.click("artifact-mode-code", cx);
        window.render_frame(cx);
        window.click("artifact-line-2", cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.selected_line_range(),
            Some((2, 2))
        );

        window.click("artifact-pane-ask-selection", cx);
        window.render_frame(cx);
        let composer_val = view.read(cx).composer_input().read(cx).value().to_string();
        assert!(
            composer_val.contains("src/main.rs")
                && composer_val.contains("L2")
                && composer_val.contains("hello v2"),
            "Ask about selection must quote filename, line number, and line text into composer, got: {composer_val:?}"
        );

        // 4. Save… emits AppCommand::ExportArtifact without performing disk I/O in shale-ui.
        // A double click must save once, because a second save would leave a numbered copy.
        window.double_click("artifact-pane-save", cx);
        window.render_frame(cx);
        let cmds = captured.lock().expect("lock captured commands");
        let saves = cmds
            .iter()
            .filter(|c| matches!(c, AppCommand::ExportArtifact { .. }))
            .count();
        assert_eq!(saves, 1, "{cmds:?}");
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                AppCommand::ExportArtifact { filename, content }
                    if filename == "main.rs" && content.contains("hello v2")
            )),
            "Save… must emit AppCommand::ExportArtifact, got: {cmds:?}"
        );
        drop(cmds);

        // 5. Switch to Mermaid artifact pill -> opens native Preview mode.
        let mermaid_pill_id =
            gpui_kit::SharedString::from(format!("artifact-pill-{}-1", a2.as_uuid()));
        window.click(mermaid_pill_id, cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::Preview
        );
        assert!(
            window.try_find("artifact-preview-view").is_some(),
            "Mermaid artifact should render native GPUI Preview"
        );

        // 6. Pressing Escape closes the Artifact Pane and restores the Inspector.
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().artifact_pane.open,
            "Escape must close the Artifact Pane"
        );
        assert!(
            window.try_find("shale-artifact-pane").is_none(),
            "Artifact Pane must be unmounted after Escape"
        );
        assert!(
            !view.read(cx).state().inspector_collapsed,
            "Closing Artifact Pane must restore the previously-open Inspector"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn artifact_pane_keyboard_shortcuts_and_live_streaming_update(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Shortcuts & Streaming"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Write config"))
        .expect("u1");
    let a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:src/cfg.rs\npub const A: usize = 1;\n```",
            MessageStatus::Complete,
        ))
        .expect("a1");
    let u2 = tree
        .insert_message(Message::user(conv_id, Some(a1), "Stream v2"))
        .expect("u2");
    let a2 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:src/cfg.rs\npub const A: usize = 2;",
            MessageStatus::Streaming,
        ))
        .expect("a2");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root_focus = view.read(cx).focus_handle(cx);
        root_focus.focus(window, cx);

        // Toggle open via Cmd/Ctrl+Shift+E
        window.press(&mod_shortcut("shift-e"), cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().artifact_pane.open);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 1);

        // Stream additional tokens into the open code fence -> pane updates live.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id: conv_id,
                    message_id: a2,
                    text_delta: "\npub const B: usize = 3;\n```".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let (_, rev) = view
            .read(cx)
            .state()
            .active_artifact_revision()
            .expect("active revision");
        assert!(rev.content.contains("pub const B: usize = 3;"));
        assert!(rev.closed);

        // Cycle view mode via Cmd/Ctrl+Shift+D: Code -> UnifiedDiff -> SplitDiff -> Code
        window.press(&mod_shortcut("shift-d"), cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::UnifiedDiff
        );
        window.press(&mod_shortcut("shift-d"), cx);
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::SplitDiff
        );

        // Step version back to v1 via Cmd/Ctrl+[
        window.press(&mod_shortcut("["), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 0);
        // v1 has no previous version so view mode falls back cleanly to Code
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::Code
        );

        // Step version forward to v2 via Cmd/Ctrl+]
        window.press(&mod_shortcut("]"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 1);

        // Copy active artifact via Cmd/Ctrl+Shift+C
        window.press(&mod_shortcut("shift-c"), cx);
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Copied artifact"),
            "Cmd/Ctrl+Shift+C should copy active artifact and show toast"
        );

        // Toggle closed via Cmd/Ctrl+Shift+E
        window.press(&mod_shortcut("shift-e"), cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().artifact_pane.open);
    })
    .unwrap();
}

#[gpui_kit::test]
fn artifact_version_shortcuts_work_while_the_composer_has_focus(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Versions"));
    let conv_id = tree.conversation().id;
    let mut parent = None;
    for version in 1..=2 {
        let user = tree
            .insert_message(Message::user(conv_id, parent, "Write config"))
            .expect("user message");
        let reply = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(user),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                format!("```rust:src/cfg.rs\npub const A: usize = {version};\n```"),
                MessageStatus::Complete,
            ))
            .expect("assistant message");
        parent = Some(reply);
    }
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("draft", window, cx);
            input.focus(window, cx);
        });
        window.render_frame(cx);

        window.press(&mod_shortcut("shift-e"), cx);
        window.render_frame(cx);
        composer.update(cx, |input, cx| input.focus(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().artifact_pane.open);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 1);

        // gpui-kit binds these keys to Outdent and Indent in every text input. The composer is an
        // auto-growing textarea, which does not indent, so the keys must still reach Shale.
        window.press(&mod_shortcut("["), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 0);
        assert_eq!(composer.read(cx).value().as_ref(), "draft");

        window.press(&mod_shortcut("]"), cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 1);
        assert_eq!(composer.read(cx).value().as_ref(), "draft");
    })
    .unwrap();
}

#[gpui::test]
fn artifact_pane_esc_precedence_and_mode_guard(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Esc Precedence"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "write code"))
        .expect("u1");
    let _a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:main.rs\nfn main() {\n    println!(\"hi\");\n}\n```",
            MessageStatus::Complete,
        ))
        .expect("a1");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view, _captured) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.open_artifact_by_id("file:main.rs".to_owned(), None, None, window, cx);
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().artifact_pane.open);

        // 1. Open Quick Ask while Artifact Pane is open -> Esc dismisses Quick Ask ONLY.
        view.update(cx, |v, cx| v.toggle_quick_ask(window, cx));
        window.render_frame(cx);
        assert!(view.read(cx).state().quick_ask_open);
        assert!(view.read(cx).state().artifact_pane.open);

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().quick_ask_open,
            "Esc should dismiss Quick Ask"
        );
        assert!(
            view.read(cx).state().artifact_pane.open,
            "Esc dismissing Quick Ask must NOT close Artifact Pane"
        );

        // 2. Open Model Picker while Artifact Pane is open -> Esc closes Model Picker ONLY.
        view.update(cx, |v, cx| {
            v.state_mut().model_picker_target = Some(shale_ui::ModelPickerTarget::ActiveChat);
            cx.notify();
        });
        window.render_frame(cx);
        assert!(view.read(cx).state().model_picker_target.is_some());

        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().model_picker_target.is_none(),
            "Esc should close Model Picker"
        );
        assert!(
            view.read(cx).state().artifact_pane.open,
            "Esc closing Model Picker must NOT close Artifact Pane"
        );

        // 3. In Arena mode, Artifact Pane is hidden -> Esc must NOT close it.
        view.update(cx, |v, cx| v.set_mode(AppMode::Arena, window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            view.read(cx).state().artifact_pane.open,
            "Esc in Arena mode must NOT close hidden Artifact Pane"
        );

        // 4. Back in Chat mode with no transient overlays -> Esc closes Artifact Pane.
        view.update(cx, |v, cx| v.set_mode(AppMode::Chat, window, cx));
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().artifact_pane.open,
            "Esc in Chat mode with no overlays should close Artifact Pane"
        );
    })
    .unwrap();
}

#[gpui::test]
fn artifact_pane_left_edge_drag_resize_and_release_outside_pane(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Drag Resize"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "write code"))
        .expect("u1");
    let _a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```rust:resize.rs\nfn main() {\n    println!(\"resize\");\n}\n```",
            MessageStatus::Complete,
        ))
        .expect("a1");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view, _captured) = mount_window(cx, state);

    let (initial_w, pane_bounds) = cx
        .update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.open_artifact_by_id("file:resize.rs".to_owned(), None, None, window, cx);
            });
            window.render_frame(cx);
            let initial_w = view.read(cx).state().artifact_pane.width_px;
            let pane_bounds = window
                .try_find("shale-artifact-pane")
                .expect("artifact pane must render")
                .bounds();
            (initial_w, pane_bounds)
        })
        .unwrap();

    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);

    // Mouse down on the left-edge resize handle (2px inside left edge of pane).
    let handle_pt = point(pane_bounds.origin.x + px(2.), pane_bounds.center().y);
    vcx.simulate_mouse_down(
        handle_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| view
            .read(cx)
            .state()
            .artifact_pane
            .resizing_anchor
            .is_some()),
        "mouse down on resize handle should set resizing_anchor"
    );

    // Drag LEFT by 80px (outside #shale-artifact-pane's hitbox, into chat thread).
    let drag_left_pt = point(pane_bounds.origin.x - px(78.), pane_bounds.center().y);
    vcx.simulate_mouse_move(
        drag_left_pt,
        Some(gpui_kit::MouseButton::Left),
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();
    let widened_w = vcx.read(|cx| view.read(cx).state().artifact_pane.width_px);
    assert!(
        widened_w > initial_w + 50.0,
        "dragging left outside pane must widen pane (initial={initial_w}, widened={widened_w})"
    );

    // Release mouse outside #shale-artifact-pane -> must clear resizing_anchor.
    vcx.simulate_mouse_up(
        drag_left_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();
    assert!(
        vcx.read(|cx| view
            .read(cx)
            .state()
            .artifact_pane
            .resizing_anchor
            .is_none()),
        "releasing mouse outside pane must clear resizing_anchor"
    );

    // Subsequent hover move without mouse button must NOT alter pane width.
    let hover_pt = point(pane_bounds.origin.x + px(100.), pane_bounds.center().y);
    vcx.simulate_mouse_move(hover_pt, None, gpui_kit::Modifiers::default());
    vcx.run_until_parked();
    let after_hover_w = vcx.read(|cx| view.read(cx).state().artifact_pane.width_px);
    assert!(
        (after_hover_w - widened_w).abs() < 0.01,
        "hovering after release must not hijack pane width"
    );
}

#[gpui::test]
fn artifact_pane_mermaid_preview_does_not_collide_with_row_zero(cx: &mut TestAppContext) {
    // Put a Mermaid diagram in message row 0 (first message in thread) AND open it in
    // Artifact Pane Preview mode so both render simultaneously in ShaleRootView.
    let mut tree = ConversationTree::new(Conversation::new("Mermaid Row 0"));
    let conv_id = tree.conversation().id;
    let _m0 = tree
        .insert_message(Message::assistant(
            conv_id,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```mermaid\nflowchart TD\n    A[Start] --> B[Finish]\n```",
            MessageStatus::Complete,
        ))
        .expect("m0");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view, _captured) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            let branch = v.state().branch_artifacts();
            let mermaid_id = branch
                .first()
                .expect("mermaid artifact should be extracted from row 0")
                .id
                .clone();
            v.open_artifact_by_id(
                mermaid_id,
                Some(0),
                Some(shale_ui::ArtifactViewMode::Preview),
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            view.read(cx).state().artifact_pane.view_mode,
            shale_ui::ArtifactViewMode::Preview
        );
        assert!(
            window.try_find("artifact-preview-view").is_some(),
            "artifact preview must render cleanly alongside row-0 Mermaid card"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn artifact_pane_shows_diff_without_hunk_ranges(cx: &mut TestAppContext) {
    // Regression test for #512: the Diff view said "No differences between revisions."
    let mut tree = ConversationTree::new(Conversation::new("Loose diff"));
    let conv_id = tree.conversation().id;
    let user = tree
        .insert_message(Message::user(conv_id, None, "Fix app.py"))
        .expect("user message");
    let reply = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(user),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            "```diff\n--- a/app.py\n+++ b/app.py\n@@\n def f():\n-    return 1\n+    return 2\n```",
            MessageStatus::Complete,
        ))
        .expect("assistant message");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let cb: CommandCallback = Arc::new(|_| {});
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        Root::new(view, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click(
            gpui_kit::SharedString::from(format!("artifact-pill-{}-0", reply.as_uuid())),
            cx,
        );
        window.render_frame(cx);
        assert!(
            window.try_find("artifact-diff-unified").is_some(),
            "a diff artifact opens in the Diff view"
        );
        assert!(
            window.try_find("artifact-hunk-header-0").is_some(),
            "the hunk must render instead of the empty state"
        );
    })
    .expect("window update");
}

/// Opens a window of `width` and returns it with the preferences it saves.
fn open_with_saved_preferences(
    cx: &mut TestAppContext,
    state: shale_ui::ShaleUiState,
    width: f32,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<ShaleRootView>,
    Arc<Mutex<Vec<shale_core::AppPreferences>>>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let saves = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&saves);
    let on_command: CommandCallback = Arc::new(move |command| {
        if let AppCommand::SavePreferences { preferences } = command {
            sink.lock().unwrap().push(preferences);
        }
    });
    let mut content = None;
    let handle = cx.open_window(size(px(width), px(800.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, on_command, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    (
        handle.into(),
        content.expect("root view constructed"),
        saves,
    )
}

#[gpui_kit::test]
fn artifact_pane_saves_open_state_and_width_without_the_auto_collapse(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.inspector_collapsed = false;
    let (handle, view, saves) = open_with_saved_preferences(cx, state, 1200.);

    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.toggle_artifact_pane(window, cx));
        assert!(view.read(cx).state().inspector_collapsed);
    })
    .unwrap();
    {
        let saves = saves.lock().unwrap();
        assert_eq!(saves.len(), 1);
        assert!(saves[0].artifact_pane_open);
        assert!(!saves[0].inspector_collapsed, "the user never collapsed it");
    }

    let left_edge = cx
        .update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let pane = window.try_find("shale-artifact-pane").expect("pane");
            point(pane.bounds().origin.x + px(2.), pane.bounds().center().y)
        })
        .unwrap();
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle, cx);
    let (left, none) = (gpui_kit::MouseButton::Left, gpui_kit::Modifiers::default());
    vcx.simulate_mouse_down(left_edge, left, none);
    for step in 1..=4_u8 {
        let position = point(left_edge.x - px(20. * f32::from(step)), left_edge.y);
        vcx.simulate_mouse_move(position, Some(left), none);
    }
    assert_eq!(saves.lock().unwrap().len(), 1, "saved during the drag");
    vcx.simulate_mouse_up(point(left_edge.x - px(80.), left_edge.y), left, none);
    {
        let saves = saves.lock().unwrap();
        assert_eq!(saves.len(), 2, "one save per drag");
        assert_eq!(saves[1].artifact_pane_width_px, 540.0);
    }

    cx.update_window(handle, |_, _, cx| {
        view.update(cx, |view, cx| view.close_artifact_pane(cx));
    })
    .unwrap();
    assert!(!saves.lock().unwrap()[2].artifact_pane_open);
}

#[gpui_kit::test]
fn restored_artifact_pane_makes_room_only_in_a_narrow_window(cx: &mut TestAppContext) {
    for (width, collapsed) in [(1200., true), (1600., false)] {
        let mut state = shale_ui::ShaleUiState::default();
        state.multi_window_scoped = true;
        let (handle, view, _) = open_with_saved_preferences(cx, state, width);
        cx.update_window(handle, |_, window, cx| {
            let preferences = shale_core::AppPreferences {
                inspector_collapsed: false,
                artifact_pane_open: true,
                ..Default::default()
            };
            view.update(cx, |view, cx| {
                view.apply_core_event(CoreEvent::PreferencesLoaded { preferences }, window, cx);
            });
            let state = view.read(cx).state();
            assert!(state.artifact_pane.open);
            assert_eq!(state.inspector_collapsed, collapsed, "at {width}px");
            assert!(!state.to_preferences().inspector_collapsed);
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn reopening_the_last_chat_can_be_turned_off_in_settings(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = shale_ui::AppMode::Settings;
    state.settings_tab = shale_ui::SettingsTab::General;
    let (handle, view, saves) = open_with_saved_preferences(cx, state, 1440.);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("general-restore-last-chat", cx);
        assert!(!view.read(cx).state().restore_last_conversation);
    })
    .unwrap();
    assert!(!saves.lock().unwrap()[0].restore_last_conversation);
}
