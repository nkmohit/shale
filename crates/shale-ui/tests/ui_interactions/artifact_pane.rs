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
fn artifact_pane_virtualizes_large_code_artifact_with_shift_click_and_scroll_reset(
    cx: &mut TestAppContext,
) {
    let v1_body: String = (1..=2_050)
        .map(|n| format!("pub const V1_LINE_{n}: usize = {n}; // v1_line_{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let v2_body: String = (1..=2_200)
        .map(|n| format!("pub const V2_LINE_{n}: usize = {n}; // v2_line_{n}"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut tree = ConversationTree::new(Conversation::new("Large Virtualized Artifact"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Generate a 2050-line file"))
        .expect("u1");
    let a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:src/large.rs\n{v1_body}\n```"),
            MessageStatus::Complete,
        ))
        .expect("a1");
    let u2 = tree
        .insert_message(Message::user(conv_id, Some(a1), "Expand to 2200 lines"))
        .expect("u2");
    let _a2 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:src/large.rs\n{v2_body}\n```"),
            MessageStatus::Complete,
        ))
        .expect("a2");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    let (handle, view, _captured) = mount_window(cx, state);

    // 1. Open v2 (2,200 lines) and confirm only visible viewport rows are materialized.
    let (line_3_center, line_7_center) = cx
        .update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.open_artifact_by_id("file:src/large.rs".to_owned(), None, None, window, cx);
            });
            window.render_frame(cx);

            assert!(
                window.try_find("artifact-code-scroll").is_some(),
                "virtualized uniform_list code scroll container must render"
            );
            assert!(
                window.try_find("artifact-code-truncation-notice").is_some(),
                "2,200-line artifact must display the truncation notice banner"
            );
            assert!(
                window.try_find("artifact-line-1").is_some(),
                "line 1 must be visible at initial scroll offset"
            );
            assert!(
                window.try_find("artifact-line-1500").is_none(),
                "off-screen line 1500 must be virtualized away"
            );

            let mounted_count = (1..=2_000)
                .filter(|line_no| {
                    window
                        .try_find(gpui_kit::SharedString::from(format!(
                            "artifact-line-{line_no}"
                        )))
                        .is_some()
                })
                .count();
            assert!(
                mounted_count > 10 && mounted_count <= 80,
                "expected only visible viewport rows (~25-60) to be mounted, got {mounted_count}"
            );

            let l3 = window
                .try_find("artifact-line-3")
                .expect("artifact-line-3 must be visible")
                .bounds()
                .center();
            let l7 = window
                .try_find("artifact-line-7")
                .expect("artifact-line-7 must be visible")
                .bounds()
                .center();
            (l3, l7)
        })
        .unwrap();

    // 2. Verify click and Shift-click range selection on virtualized rows.
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
    vcx.simulate_mouse_down(
        line_3_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        line_3_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| view.read(cx).state().artifact_pane.selected_line_range()),
        Some((3, 3)),
        "clicking line 3 must select line 3"
    );

    vcx.simulate_mouse_down(
        line_7_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::shift(),
    );
    vcx.simulate_mouse_up(
        line_7_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::shift(),
    );
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| view.read(cx).state().artifact_pane.selected_line_range()),
        Some((3, 7)),
        "Shift-clicking line 7 after line 3 must select range L3-L7"
    );

    // 3. Scroll far down to line 1501 (0-based index 1500) and verify virtualization + selection.
    let (line_1501_center, line_1505_center) = vcx.update(|window, cx| {
        view.read(cx)
            .artifact_code_scroll_handle()
            .scroll_to_item_strict(1_500, gpui_kit::ScrollStrategy::Top);
        window.render_frame(cx);

        assert!(
            window.try_find("artifact-line-1").is_none(),
            "line 1 must be virtualized away after scrolling to line 1501"
        );
        let l1501 = window
            .try_find("artifact-line-1501")
            .expect("line 1501 must mount after scrolling to index 1500")
            .bounds()
            .center();
        let l1505 = window
            .try_find("artifact-line-1505")
            .expect("line 1505 must be visible near line 1501")
            .bounds()
            .center();

        let mounted_after_scroll = (1..=2_000)
            .filter(|line_no| {
                window
                    .try_find(gpui_kit::SharedString::from(format!(
                        "artifact-line-{line_no}"
                    )))
                    .is_some()
            })
            .count();
        assert!(
            mounted_after_scroll > 10 && mounted_after_scroll <= 80,
            "expected only visible viewport rows after scroll, got {mounted_after_scroll}"
        );
        (l1501, l1505)
    });

    vcx.simulate_mouse_down(
        line_1501_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.simulate_mouse_up(
        line_1501_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    vcx.run_until_parked();
    vcx.simulate_mouse_down(
        line_1505_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::shift(),
    );
    vcx.simulate_mouse_up(
        line_1505_center,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::shift(),
    );
    vcx.run_until_parked();
    assert_eq!(
        vcx.read(|cx| view.read(cx).state().artifact_pane.selected_line_range()),
        Some((1_501, 1_505)),
        "click + Shift-click after scrolling must select L1501-L1505"
    );

    // 4. Ask about selection quotes the scrolled range, and switching revisions resets scroll to top.
    vcx.update(|window, cx| {
        window.click("artifact-pane-ask-selection", cx);
        window.render_frame(cx);
        let composer_val = view.read(cx).composer_input().read(cx).value().to_string();
        assert!(
            composer_val.contains("src/large.rs")
                && composer_val.contains("L1501-L1505")
                && composer_val.contains("v2_line_1501")
                && composer_val.contains("v2_line_1505"),
            "Ask about selection must quote scrolled range L1501-L1505, got: {composer_val:?}"
        );

        // Switch from v2 back to v1 -> scroll handle must reset to line 1.
        window.click("artifact-version-prev", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().artifact_pane.selected_version_idx, 0);
        let offset_y: f32 = view
            .read(cx)
            .artifact_code_scroll_handle()
            .0
            .borrow()
            .base_handle
            .offset()
            .y
            .into();
        assert!(
            offset_y.abs() < 0.5,
            "switching artifact revision must reset code scroll offset to top, got y={offset_y}"
        );
        assert!(
            window.try_find("artifact-line-1").is_some(),
            "line 1 must be visible after revision switch resets scroll"
        );
        assert!(
            window.try_find("artifact-line-1501").is_none(),
            "line 1501 must no longer be mounted after revision switch resets scroll"
        );
    });
}

#[gpui_kit::test]
fn artifact_pane_narrow_mixed_utf8_horizontal_scroll_reaches_last_ascii_char(
    cx: &mut TestAppContext,
) {
    // Row 1: 100 `é` chars = 200 UTF-8 bytes (100 monospace columns).
    // Row 2: 180 ASCII chars = 180 UTF-8 bytes (180 monospace columns) ending with 'Z'.
    // Byte-length ranking would pick Row 1 and leave the tail of Row 2 unreachable.
    let accented_row = "é".repeat(100);
    let ascii_row = format!("{}Z", "x".repeat(179));
    assert!(
        accented_row.len() > ascii_row.len(),
        "precondition: accented row must have more UTF-8 bytes than ASCII row"
    );

    // Revision 2: 100 wide emoji (200 columns) alongside 150 ASCII chars (150 columns).
    let emoji_row = "😀".repeat(100);
    let ascii_150_row = "x".repeat(150);

    let mut tree = ConversationTree::new(Conversation::new("Mixed UTF-8 Horizontal Scroll"));
    let conv_id = tree.conversation().id;
    let u1 = tree
        .insert_message(Message::user(conv_id, None, "Show mixed UTF-8 lines"))
        .expect("u1");
    let a1 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u1),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:mixed.rs\n{accented_row}\n{ascii_row}\n```"),
            MessageStatus::Complete,
        ))
        .expect("a1");
    let u2 = tree
        .insert_message(Message::user(conv_id, Some(a1), "Add wide emoji revision"))
        .expect("u2");
    let a2 = tree
        .insert_message(Message::assistant(
            conv_id,
            Some(u2),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:mixed.rs\n{emoji_row}\n{ascii_150_row}"),
            MessageStatus::Streaming,
        ))
        .expect("a2");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    state.artifact_pane.width_px = 360.0;

    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let cb: CommandCallback = Arc::new(|_| {});

    // Mount at narrow 1024x700 viewport with a 360px Artifact Pane.
    let mut content = None;
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view constructed");
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);

    // 1. Open v1 (100 `é` vs 180 ASCII `x...Z`) in the narrow pane.
    let list_center = vcx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.open_artifact_by_id("file:mixed.rs".to_owned(), Some(0), None, window, cx);
        });
        window.render_frame(cx);

        let list_bounds = window
            .try_find("artifact-code-scroll")
            .expect("artifact-code-scroll must render")
            .bounds();
        let code_1_bounds = window
            .try_find("artifact-line-code-1")
            .expect("accented row code cell must render")
            .bounds();
        let code_2_bounds = window
            .try_find("artifact-line-code-2")
            .expect("ASCII row code cell must render")
            .bounds();

        assert!(
            f32::from(list_bounds.size.width) < 400.0,
            "pane must be narrow, got width={:?}",
            list_bounds.size.width
        );
        assert!(
            code_2_bounds.size.width > code_1_bounds.size.width,
            "180 ASCII chars must render wider than 100 `é` chars (ascii={:?}, accented={:?})",
            code_2_bounds.size.width,
            code_1_bounds.size.width
        );
        assert!(
            code_2_bounds.right() > list_bounds.right(),
            "180 ASCII row must overflow narrow pane before horizontal scrolling"
        );
        list_bounds.center()
    });

    // 2. Scroll horizontally all the way right via a real pointer ScrollEvent.
    vcx.simulate_event(gpui_kit::ScrollEvent {
        position: list_center,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(-5_000.), px(0.))),
        modifiers: gpui_kit::Modifiers::default(),
        touch_phase: gpui_kit::TouchPhase::Moved,
        source: gpui_kit::ScrollSource::Pointer,
    });
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        let list_bounds = window
            .try_find("artifact-code-scroll")
            .expect("artifact-code-scroll must render")
            .bounds();
        let code_2_bounds = window
            .try_find("artifact-line-code-2")
            .expect("ASCII row code cell must remain mounted after horizontal scroll")
            .bounds();
        let offset_x: f32 = view
            .read(cx)
            .artifact_code_scroll_handle()
            .0
            .borrow()
            .base_handle
            .offset()
            .x
            .into();
        let max_offset_x: f32 = view
            .read(cx)
            .artifact_code_scroll_handle()
            .0
            .borrow()
            .base_handle
            .max_offset()
            .x
            .into();

        assert!(
            offset_x < -100.0 && (offset_x.abs() - max_offset_x).abs() < 1.0,
            "horizontal scroll should reach max_offset.x (offset_x={offset_x}, max_offset_x={max_offset_x})"
        );
        assert!(
            f32::from(code_2_bounds.right()) <= f32::from(list_bounds.right()) + 0.5,
            "last ASCII character must be reachable inside narrow viewport after horizontal scroll \
             (code_2_right={:?}, viewport_right={:?}, max_offset_x={max_offset_x})",
            code_2_bounds.right(),
            list_bounds.right()
        );
        assert!(
            f32::from(code_2_bounds.right()) >= f32::from(list_bounds.right()) - 24.0,
            "horizontal scroll should stop near the end of the widest line without excessive void \
             (code_2_right={:?}, viewport_right={:?})",
            code_2_bounds.right(),
            list_bounds.right()
        );
    });

    // 3. Switch to v2 (100 wide emoji vs 150 ASCII) and verify wide glyphs are also fully reachable,
    //    then stream an even longer line via CoreEvent::StreamDelta to exercise incremental cache updates.
    vcx.update(|window, cx| {
        window.click("artifact-version-next", cx);
        window.render_frame(cx);

        let code_1_bounds = window
            .try_find("artifact-line-code-1")
            .expect("emoji row must render")
            .bounds();
        let code_2_bounds = window
            .try_find("artifact-line-code-2")
            .expect("150-ASCII row must render")
            .bounds();
        assert!(
            code_1_bounds.size.width > code_2_bounds.size.width,
            "100 double-width emoji must render wider than 150 ASCII chars"
        );
    });

    vcx.simulate_event(gpui_kit::ScrollEvent {
        position: list_center,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(-5_000.), px(0.))),
        modifiers: gpui_kit::Modifiers::default(),
        touch_phase: gpui_kit::TouchPhase::Moved,
        source: gpui_kit::ScrollSource::Pointer,
    });
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        let list_bounds = window
            .try_find("artifact-code-scroll")
            .expect("artifact-code-scroll must render")
            .bounds();
        let code_1_bounds = window
            .try_find("artifact-line-code-1")
            .expect("emoji row must remain mounted")
            .bounds();
        assert!(
            f32::from(code_1_bounds.right()) <= f32::from(list_bounds.right()) + 0.5,
            "last wide emoji must be reachable inside narrow viewport \
             (code_1_right={:?}, viewport_right={:?})",
            code_1_bounds.right(),
            list_bounds.right()
        );

        // Stream a 240-char ASCII line onto v2 -> incremental cache must widen max_offset.x.
        let max_before: f32 = view
            .read(cx)
            .artifact_code_scroll_handle()
            .0
            .borrow()
            .base_handle
            .max_offset()
            .x
            .into();
        let streamed_tail = format!("\n{}!\n```", "y".repeat(239));
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id: conv_id,
                    message_id: a2,
                    text_delta: streamed_tail,
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let max_after: f32 = view
            .read(cx)
            .artifact_code_scroll_handle()
            .0
            .borrow()
            .base_handle
            .max_offset()
            .x
            .into();
        assert!(
            max_after > max_before + 100.0,
            "streaming a wider line must expand horizontal scroll extent (before={max_before}, after={max_after})"
        );
    });

    vcx.simulate_event(gpui_kit::ScrollEvent {
        position: list_center,
        delta: gpui_kit::ScrollDelta::Pixels(point(px(-5_000.), px(0.))),
        modifiers: gpui_kit::Modifiers::default(),
        touch_phase: gpui_kit::TouchPhase::Moved,
        source: gpui_kit::ScrollSource::Pointer,
    });
    vcx.run_until_parked();

    vcx.update(|window, cx| {
        window.render_frame(cx);
        let list_bounds = window
            .try_find("artifact-code-scroll")
            .expect("artifact-code-scroll must render")
            .bounds();
        let code_3_bounds = window
            .try_find("artifact-line-code-3")
            .expect("streamed 240-char ASCII row must render")
            .bounds();
        assert!(
            f32::from(code_3_bounds.right()) <= f32::from(list_bounds.right()) + 0.5,
            "last char of newly streamed wider line must be reachable \
             (code_3_right={:?}, viewport_right={:?})",
            code_3_bounds.right(),
            list_bounds.right()
        );
    });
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

#[gpui::test]
fn artifact_pane_unclosed_mermaid_preview_stops_streaming_with_its_message(
    cx: &mut TestAppContext,
) {
    for (status, expected) in [
        (MessageStatus::Streaming, "Mermaid · streaming"),
        (
            MessageStatus::Cancelled,
            "Mermaid flowchart · TD (2 nodes · 1 edges · unterminated)",
        ),
    ] {
        let mut tree = ConversationTree::new(Conversation::new("Stopped diagram"));
        let conversation_id = tree.conversation().id;
        let message_id = tree
            .insert_message(Message::assistant(
                conversation_id,
                None,
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                "```mermaid\nflowchart TD\n    A[Start] --> B[Finish]",
                status,
            ))
            .expect("assistant message");
        let mut state = shale_ui::ShaleUiState::default();
        state.active_tree = Some(tree);
        let (handle, view, _captured) = mount_window(cx, state);

        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                let artifact = v
                    .state()
                    .branch_artifacts()
                    .first()
                    .expect("artifact")
                    .id
                    .clone();
                v.open_artifact_by_id(
                    artifact,
                    Some(0),
                    Some(shale_ui::ArtifactViewMode::Preview),
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let card_id = format!("mermaid-card-artifact-{}-v1-b0", message_id.as_uuid());
            let card = window.find(gpui_kit::SharedString::from(card_id));
            assert_eq!(card.label(), Some(expected));
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn artifact_pane_says_when_another_branch_has_versions(cx: &mut TestAppContext) {
    let mut tree = ConversationTree::new(Conversation::new("Regenerated"));
    let conv_id = tree.conversation().id;
    let user = tree
        .insert_message(Message::user(conv_id, None, "write code"))
        .expect("user message");
    let mut reply = |body: &str| {
        tree.insert_message(Message::assistant(
            conv_id,
            Some(user),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            format!("```rust:main.rs\n{body}\n```"),
            MessageStatus::Complete,
        ))
        .expect("reply");
        tree.clone()
    };
    let single = reply("fn main() {}");
    let regenerated = reply("fn main() { run() }");

    for (tree, expected) in [(single, false), (regenerated, true)] {
        let mut state = shale_ui::ShaleUiState::default();
        state.active_tree = Some(tree);
        let (handle, view, _captured) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.open_artifact_by_id("file:main.rs".to_owned(), None, None, window, cx);
            });
            window.render_frame(cx);
            assert_eq!(
                window
                    .try_find("artifact-pane-other-branch-versions")
                    .is_some(),
                expected
            );
        })
        .unwrap();
    }
}
