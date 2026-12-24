use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn branch_switcher_emits_command_and_updates_active_path(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        window.click("branch-prev", cx);
        assert_eq!(view.read(cx).state().active_message_count(), 2);
        assert_eq!(window.find("branch-counter").label(), Some("1/3"));

        window.click("branch-next", cx);
        scroller.update(cx, |s, cx| {
            s.scroll_to_offset(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(260.),
                },
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().active_message_count(), 4);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));
    })
    .unwrap();

    let recorded = commands.lock().unwrap();
    let switch_cmds: Vec<isize> = recorded
        .iter()
        .filter_map(|cmd| match cmd {
            AppCommand::SwitchBranch { delta, .. } => Some(*delta),
            _ => None,
        })
        .collect();
    assert_eq!(switch_cmds, vec![-1, 1]);
}

#[gpui_kit::test]
fn virtualized_10000_variable_height_messages_mount_and_scroll(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let scrolled_mid = scroller.update(cx, |s, cx| s.scroll_to_item(5_000, cx));
        assert!(scrolled_mid);
        window.render_frame(cx);
        assert_eq!(scroller.read(cx).logical_scroll_top().item_ix, 5_000);

        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        assert!(scroller.read(cx).is_following_tail());
    })
    .unwrap();
}

#[gpui_kit::test]
fn ten_thousand_message_layout_and_scroll_stress_latency(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let jump_targets = [0usize, 1_234, 5_000, 7_777, 9_999, 2_500, 8_888, 42, 9_500, 0];
        let mut step_ms = Vec::with_capacity(jump_targets.len());

        for &target in &jump_targets {
            let start = Instant::now();
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(target, cx));
            });
            window.render_frame(cx);
            step_ms.push(start.elapsed().as_secs_f64() * 1000.0);
            let top_ix = scroller.read(cx).logical_scroll_top().item_ix;
            if target >= 9_990 {
                assert!(
                    (9_985..=9_999).contains(&top_ix),
                    "expected tail viewport top near {target}, got {top_ix}"
                );
            } else {
                assert_eq!(top_ix, target);
            }
        }

        // Verify tail follow still works cleanly at 10k rows
        let tail_start = Instant::now();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        step_ms.push(tail_start.elapsed().as_secs_f64() * 1000.0);
        assert!(scroller.read(cx).is_following_tail());

        step_ms.sort_by(|a, b| a.total_cmp(b));
        let p50_ms = step_ms[step_ms.len() / 2];
        #[cfg(debug_assertions)]
        let max_p50_ms = 2_500.0;
        #[cfg(not(debug_assertions))]
        let max_p50_ms = 50.0;
        assert!(
            p50_ms < max_p50_ms,
            "10k message virtualized scroll layout p50 unexpectedly slow: {p50_ms:.2} ms (budget {max_p50_ms:.1} ms, samples: {step_ms:?})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn empty_state_submit_avoids_phantom_conversation_id_and_flushes_on_load(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().active_tree.is_none());

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Explain Rust Pin<T> invariants", window, cx);
        });
        window.render_frame(cx);

        // Clicking Send with no persisted conversation emits CreateConversation (NOT phantom SendMessage)
        window.click("composer-send-btn", cx);
        {
            let cmds = commands.lock().unwrap();
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, AppCommand::CreateConversation { .. }))
            );
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "must not emit SendMessage with an unpersisted phantom ConversationId"
            );
        }

        // Once engine responds with ConversationLoaded containing real persisted ID, SendMessage flushes
        let persisted_conv = shale_core::Conversation::new("Explain Rust Pin<T> invariants");
        let persisted_id = persisted_conv.id;
        let persisted_tree = shale_core::ConversationTree::new(persisted_conv);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(persisted_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let cmds = commands.lock().unwrap();
        assert!(cmds.iter().any(|c| matches!(
            c,
            AppCommand::SendMessage { conversation_id, content, .. }
            if *conversation_id == persisted_id && content.contains("Pin<T>")
        )));
    })
    .unwrap();
}

#[gpui_kit::test]
fn native_math_display_and_mermaid_diagram_render_and_degrade_cleanly(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::demo_math_mermaid_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_item(0, cx));
        window.render_frame(cx);

        // Native LaTeX math cards and Mermaid diagram card render inside the rich message
        assert!(window.try_find("math-card-r1-b1").is_some());
        assert!(window.try_find("math-card-r1-b3").is_some());
        assert!(window.try_find("mermaid-card-r1-b5").is_some());

        // Malformed Mermaid & unclosed streaming math/mermaid blocks degrade cleanly with zero panics
        let conv_id = view
            .read(cx)
            .state()
            .active_tree
            .as_ref()
            .unwrap()
            .conversation()
            .id;
        let parent_id = view.read(cx).state().active_messages().last().map(|m| m.id);
        let malformed = shale_core::Message::assistant(
            conv_id,
            parent_id,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Malformed Mermaid:\n\n```mermaid\nnot_a_valid_diagram ???\n```\n\nUnclosed streaming math:\n\n$$\\frac{1}{x",
            MessageStatus::Streaming,
        );
        view.update(cx, |v, cx| {
            if let Some(tree) = &mut v.state_mut().active_tree {
                let _ = tree.insert_message(malformed);
            }
            let count = v.state().active_message_count();
            v.scroller().update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("mermaid-card-r2-b1").is_some());
        assert!(window.try_find("math-card-r2-b3").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn display_math_in_nested_list_item_renders_as_card(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, shale_ui::demo_math_mermaid_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let (conv_id, parent_id) = {
            let state = view.read(cx).state();
            (
                state.active_tree.as_ref().unwrap().conversation().id,
                state.active_messages().last().map(|m| m.id),
            )
        };
        let message = shale_core::Message::assistant(
            conv_id,
            parent_id,
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "- a\n    - b\n      $$\n      x^2\n      $$\n      more b\n    - c\n",
            MessageStatus::Complete,
        );
        view.update(cx, |v, cx| {
            if let Some(tree) = &mut v.state_mut().active_tree {
                tree.insert_message(message).unwrap();
            }
            let count = v.state().active_message_count();
            v.scroller().update(cx, |s, cx| {
                s.reset(count, cx);
                s.scroll_to_end(cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("math-card-r2-b1").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn hover_revealed_message_actions_and_user_header_edit_branch(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        // Hovering the user turn card (row 2) reveals the header Edit & Copy actions cleanly
        window.hover(("msg-row", 2usize), cx);
        window.click(("msg-edit-branch", 2usize), cx);
        assert!(view.read(cx).state().editing_message_id.is_some());
        assert!(
            view.read(cx)
                .composer_input()
                .read(cx)
                .value()
                .contains("Cargo.toml")
        );

        // Latest assistant message (row 3) has actions immediately visible without hovering
        window.click(("msg-copy", 3usize), cx);
        assert!(view.read(cx).state().copied_message_id.is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn native_math_boxes_stacked_labels_and_tags_render_without_raw_latex(cx: &mut TestAppContext) {
    let mut state = shale_ui::demo_math_mermaid_state();
    let conv_id = state.active_tree.as_ref().unwrap().conversation().id;
    let parent_id = state.active_messages().last().map(|m| m.id);
    let math = shale_core::Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Bayes:\n\n$$P(A \\mid B) = \\boxed{\\frac{1}{2}} \\tag{1}$$\n\nLabels:\n\n$$\\underbrace{x+y}_{n} \\overset{def}{=} \\overbrace{a+b}^{m} \\xrightarrow[g]{f} \\customcmd z$$",
        MessageStatus::Complete,
    );
    if let Some(tree) = &mut state.active_tree {
        let _ = tree.insert_message(math);
    }

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        assert_eq!(
            window.find("math-card-r2-b1").label(),
            Some("Math: P(A ∣ B) = 1/2 (1)")
        );
        assert_eq!(
            window.find("math-card-r2-b3").label(),
            Some("Math: (x + y)ₙ =ᵈᵉᶠ (a + b)ᵐ →_gᶠ \\customcmd z")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn native_mermaid_sequence_and_state_diagrams_render_cleanly(cx: &mut TestAppContext) {
    let mut state = shale_ui::demo_math_mermaid_state();
    let conv_id = state.active_tree.as_ref().unwrap().conversation().id;
    let parent_id = state.active_messages().last().map(|m| m.id);
    let seq_and_state = shale_core::Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sequence diagram:\n\n```mermaid\nsequenceDiagram\n    participant UI as Shale UI\n    participant Engine as ShaleEngine\n    UI->>Engine: SendMessage\n    Engine-->>UI: StreamDelta\n```\n\nState diagram:\n\n```mermaid\nstateDiagram-v2\n    [*] --> Idle\n    Idle --> Streaming\n    Streaming --> [*]\n```",
        MessageStatus::Complete,
    );
    if let Some(tree) = &mut state.active_tree {
        let _ = tree.insert_message(seq_and_state);
    }

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        assert!(
            window
                .find("mermaid-card-r2-b1")
                .label()
                .is_some_and(|l| l.contains("sequenceDiagram"))
        );
        assert!(
            window
                .find("mermaid-card-r2-b3")
                .label()
                .is_some_and(|l| l.contains("stateDiagram-v2"))
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_355_wide_mermaid_shows_complete_first_node_at_900x600_scrolls_to_end_and_survives_resize(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let mut state = shale_ui::demo_math_mermaid_state();
    state.sidebar_collapsed = false;

    let mut content = None;
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view mounted");
    let win: gpui_kit::AnyWindowHandle = handle.into();

    // 1. Initial paint at 900x600 with sidebar open: first node ("User Prompt") must be
    //    completely visible (never left-cropped), scroll affordance must be shown, and
    //    the last node ("Cited Context") overflows to the right.
    let scroll_center = cx
        .update_window(win, |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);

            assert!(
                window.try_find("shale-sidebar").is_some(),
                "sidebar should be open in 900x600 repro"
            );
            assert!(
                window.try_find("mermaid-scroll-hint-r1-b5").is_some(),
                "overflowing Mermaid diagram at 900x600 should display a horizontal scroll hint"
            );

            let viewport = window.find("mermaid-scroll-r1-b5").bounds();
            let first = window.find("mermaid-node-r1-b5-0");
            let last = window.find("mermaid-node-r1-b5-5");
            assert_eq!(first.label(), Some("User Prompt"));
            assert_eq!(last.label(), Some("Cited Context"));

            let first_b = first.bounds();
            let last_b = last.bounds();
            assert!(
                first_b.left() >= viewport.left() && first_b.right() <= viewport.right(),
                "start node must be 100% visible on initial paint at 900x600 (first={first_b:?}, viewport={viewport:?})"
            );
            assert!(
                last_b.right() > viewport.right(),
                "wide LR flowchart should overflow to the right at 900x600 before scrolling (last={last_b:?}, viewport={viewport:?})"
            );
            viewport.center()
        })
        .unwrap();

    // 2. Scroll horizontally to the right -> last node ("Cited Context") becomes 100% visible.
    {
        let mut vcx = gpui_kit::VisualTestContext::from_window(win, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position: scroll_center,
            delta: gpui::ScrollDelta::Pixels(point(px(-400.), px(0.))),
            ..Default::default()
        });
    }
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let viewport = window.find("mermaid-scroll-r1-b5").bounds();
        let last_b = window.find("mermaid-node-r1-b5-5").bounds();
        assert!(
            last_b.left() >= viewport.left() && last_b.right() <= viewport.right(),
            "end node must be 100% reachable by horizontal scrolling (last={last_b:?}, viewport={viewport:?})"
        );
    })
    .unwrap();

    // 3. Scroll horizontally back to the left -> first node ("User Prompt") is 100% visible again.
    {
        let mut vcx = gpui_kit::VisualTestContext::from_window(win, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position: scroll_center,
            delta: gpui::ScrollDelta::Pixels(point(px(400.), px(0.))),
            ..Default::default()
        });
    }
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let viewport = window.find("mermaid-scroll-r1-b5").bounds();
        let first_b = window.find("mermaid-node-r1-b5-0").bounds();
        assert!(
            first_b.left() >= viewport.left() && first_b.right() <= viewport.right(),
            "scrolling back left must restore the complete start node (first={first_b:?}, viewport={viewport:?})"
        );
    })
    .unwrap();

    // 4. Resize to 1440x900 -> full diagram fits cleanly with both endpoints visible and no hint.
    cx.simulate_window_resize(win, size(px(1440.), px(900.)));
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let viewport = window.find("mermaid-scroll-r1-b5").bounds();
        let first_b = window.find("mermaid-node-r1-b5-0").bounds();
        let last_b = window.find("mermaid-node-r1-b5-5").bounds();
        assert!(
            first_b.left() >= viewport.left() && first_b.right() <= viewport.right(),
            "start node must fit at 1440x900 (first={first_b:?}, viewport={viewport:?})"
        );
        assert!(
            last_b.left() >= viewport.left() && last_b.right() <= viewport.right(),
            "end node must fit at 1440x900 (last={last_b:?}, viewport={viewport:?})"
        );
        let left_margin: f32 = (first_b.left() - viewport.left()).into();
        let right_margin: f32 = (viewport.right() - last_b.right()).into();
        assert!(
            (left_margin - right_margin).abs() <= 2.5,
            "diagram that fits at 1440x900 should remain centered (left_margin={left_margin}, right_margin={right_margin})"
        );
        assert!(
            window.try_find("mermaid-scroll-hint-r1-b5").is_none(),
            "scroll hint should hide when the full diagram fits at 1440x900"
        );
    })
    .unwrap();

    // 5. Resize back down to 900x600 -> start node remains uncropped and scrolling still reaches end node.
    cx.simulate_window_resize(win, size(px(900.), px(600.)));
    let narrow_center_after = cx
        .update_window(win, |_, window, cx| {
            window.render_frame(cx);
            let viewport = window.find("mermaid-scroll-r1-b5").bounds();
            let first_b = window.find("mermaid-node-r1-b5-0").bounds();
            assert!(
                first_b.left() >= viewport.left() && first_b.right() <= viewport.right(),
                "start node must stay uncropped after resizing back to 900x600 (first={first_b:?}, viewport={viewport:?})"
            );
            assert!(window.try_find("mermaid-scroll-hint-r1-b5").is_some());
            viewport.center()
        })
        .unwrap();

    {
        let mut vcx = gpui_kit::VisualTestContext::from_window(win, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position: narrow_center_after,
            delta: gpui::ScrollDelta::Pixels(point(px(-400.), px(0.))),
            ..Default::default()
        });
    }
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let viewport = window.find("mermaid-scroll-r1-b5").bounds();
        let last_b = window.find("mermaid-node-r1-b5-5").bounds();
        assert!(
            last_b.left() >= viewport.left() && last_b.right() <= viewport.right(),
            "end node must remain reachable by scrolling after resizing back to 900x600 (last={last_b:?}, viewport={viewport:?})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn issue_355_medium_mermaid_scales_to_fit_and_extra_wide_diagram_scrolls_cleanly(
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    state.sidebar_collapsed = false;
    let conv = Conversation::new("Mermaid Viewport Scaling");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Render medium and very wide flowcharts.");
    let reply = concat!(
        "Medium flowchart that scales to fit at 900x600:\n\n",
        "```mermaid\n",
        "flowchart LR\n",
        "    In([Input Query]) --> Parse[Parser Step] --> Plan[Query Plan] --> Out([Result Set])\n",
        "```\n\n",
        "Very wide pipeline that stays readable and scrolls horizontally:\n\n",
        "```mermaid\n",
        "flowchart LR\n",
        "    S1([Ingest]) --> S2[Tokenize] --> S3[Embed] --> S4[Index] --> S5[Search] --> S6[Rerank] --> S7[Verify] --> S8([Answer])\n",
        "```"
    );
    let asst = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        reply,
        MessageStatus::Complete,
    );
    let tree = ConversationTree::from_messages(conv, vec![user, asst]).expect("valid tree");
    state.active_tree = Some(tree);

    let mut content = None;
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view mounted");
    let win: gpui_kit::AnyWindowHandle = handle.into();

    let wide_center = cx
        .update_window(win, |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);

            // Medium flowchart (block 1): fits cleanly inside 900x600 without scrolling.
            let med_vp = window.find("mermaid-scroll-r1-b1").bounds();
            let med_first = window.find("mermaid-node-r1-b1-0").bounds();
            let med_last = window.find("mermaid-node-r1-b1-3").bounds();
            assert!(
                med_first.left() >= med_vp.left() && med_first.right() <= med_vp.right(),
                "medium diagram start node should fit without cropping (first={med_first:?}, vp={med_vp:?})"
            );
            assert!(
                med_last.left() >= med_vp.left() && med_last.right() <= med_vp.right(),
                "medium diagram end node should fit at readable scale without scrolling (last={med_last:?}, vp={med_vp:?})"
            );
            assert!(
                window.try_find("mermaid-scroll-hint-r1-b1").is_none(),
                "medium diagram that fits cleanly should not display a scroll hint"
            );

            // Extra-wide 8-stage pipeline (block 3): starts left-aligned with S1 completely visible.
            let wide_vp = window.find("mermaid-scroll-r1-b3").bounds();
            let wide_first = window.find("mermaid-node-r1-b3-0");
            let wide_last = window.find("mermaid-node-r1-b3-7");
            assert_eq!(wide_first.label(), Some("Ingest"));
            assert_eq!(wide_last.label(), Some("Answer"));
            let wf = wide_first.bounds();
            let wl = wide_last.bounds();
            assert!(
                wf.left() >= wide_vp.left() && wf.right() <= wide_vp.right(),
                "extra-wide diagram must show complete start node on first paint (first={wf:?}, vp={wide_vp:?})"
            );
            assert!(
                wl.right() > wide_vp.right(),
                "extra-wide diagram should overflow to the right before scrolling (last={wl:?}, vp={wide_vp:?})"
            );
            assert!(window.try_find("mermaid-scroll-hint-r1-b3").is_some());
            wide_vp.center()
        })
        .unwrap();

    // Scroll all the way right -> final node ("Answer") becomes completely visible.
    {
        let mut vcx = gpui_kit::VisualTestContext::from_window(win, cx);
        vcx.simulate_event(gpui::ScrollEvent {
            position: wide_center,
            delta: gpui::ScrollDelta::Pixels(point(px(-1500.), px(0.))),
            ..Default::default()
        });
    }
    cx.update_window(win, |_, window, cx| {
        window.render_frame(cx);
        let wide_vp = window.find("mermaid-scroll-r1-b3").bounds();
        let wl = window.find("mermaid-node-r1-b3-7").bounds();
        assert!(
            wl.left() >= wide_vp.left() && wl.right() <= wide_vp.right(),
            "extra-wide diagram end node must be completely reachable via horizontal scroll (last={wl:?}, vp={wide_vp:?})"
        );
    })
    .unwrap();
}

/// A `$$` block that never closes holds the rest of the reply as plain text, so its card must
/// wrap that text to the card width instead of cutting it off at the right edge.
#[gpui_kit::test]
fn unclosed_math_card_wraps_long_text_at_900x600(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });

    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    state.sidebar_collapsed = false;
    let conv = Conversation::new("Unclosed Math");
    let conv_id = conv.id;
    // The relation must not turn the words into a formula, which would not wrap.
    let long_line = "alpha = beta gamma delta ".repeat(25);
    let mut messages: Vec<Message> = Vec::new();
    for body in ["alpha = beta", long_line.trim()] {
        let user = Message::user(conv_id, messages.last().map(|m| m.id), "Explain.");
        let reply = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!("Derivation:\n\n$$\n{body}"),
            MessageStatus::Complete,
        );
        messages.extend([user, reply]);
    }
    state.active_tree = Some(ConversationTree::from_messages(conv, messages).expect("valid tree"));

    let mut content = None;
    let handle = cx.open_window(size(px(900.), px(600.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.expect("root view mounted");
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        let one_line: f32 = window.find("math-card-r1-b1").bounds().size.height.into();
        let wrapped: f32 = window.find("math-card-r3-b1").bounds().size.height.into();
        assert!(
            wrapped > one_line + 60.0,
            "a long unclosed math line must wrap onto several lines (one_line={one_line}, wrapped={wrapped})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn mermaid_subgraphs_and_composite_states_render_titled_containers(cx: &mut TestAppContext) {
    let mut state = shale_ui::demo_math_mermaid_state();
    let conv_id = state.active_tree.as_ref().unwrap().conversation().id;
    let parent_id = state.active_messages().last().map(|m| m.id);
    let grouped = shale_core::Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Flow:\n\n```mermaid\nflowchart LR\n subgraph api [API Layer]\n A-->B\n end\n subgraph db [DB]\n C\n end\n api --> db\n```\n\nState:\n\n```mermaid\nstateDiagram-v2\n state Running {\n [*] --> Sub\n }\n state split <<fork>>\n Running --> split\n```",
        MessageStatus::Complete,
    );
    if let Some(tree) = &mut state.active_tree {
        let _ = tree.insert_message(grouped);
    }

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        let label_of = |window: &mut gpui_kit::Window, id: &'static str| {
            window.find(id).label().map(|label| label.to_string())
        };
        assert_eq!(
            label_of(window, "mermaid-card-r2-b1").as_deref(),
            Some("Mermaid flowchart · LR (3 nodes · 2 edges · 2 groups)")
        );
        assert_eq!(
            label_of(window, "mermaid-group-r2-b1-0").as_deref(),
            Some("API Layer")
        );
        assert_eq!(
            label_of(window, "mermaid-group-r2-b1-1").as_deref(),
            Some("DB")
        );
        assert_eq!(
            label_of(window, "mermaid-group-r2-b3-0").as_deref(),
            Some("Running")
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn reply_badge_counts_unspaced_scripts_when_usage_is_missing(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    let conv = Conversation::new("Japanese reply without usage");
    let user = Message::user(conv.id, None, "Say something in Japanese.");
    let reply_text = "日本語のテキストを入力してください。これはテストです。";
    let reply = Message::assistant(
        conv.id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "local-model",
        reply_text,
        MessageStatus::Complete,
    );
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    let (handle, _view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        // 27 characters, two of them full stops.
        let tokens = shale_core::estimate_tokens(reply_text);
        assert_eq!(tokens, 27);
        assert_eq!(
            window.find("msg-word-token-badge-1").label(),
            Some(format!("25 words · {tokens} tok").as_str())
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn stopped_message_renders_badge_partial_usage_continue_action_and_never_zero_tps(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    let conv = Conversation::new("Stopped Message Test");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Explain Rust async cancellation.");
    let asst = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4o",
        "Async cancellation in Rust happens when a Future is dropped before completion.",
        MessageStatus::Streaming,
    );
    let asst_id = asst.id;
    let tree = ConversationTree::from_messages(conv, vec![user, asst]).expect("valid tree");
    state.active_tree = Some(tree);
    state.token_rate_samples.clear();

    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // 1) Finish stream as Cancelled with partial usage & positive tok/s.
        let partial_usage = TokenUsage {
            input_tokens: 0,
            output_tokens: 224,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        };
        let partial_latency = ResponseLatency::from_metrics(136, 3_200, 224);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: Some(partial_usage),
                    latency: Some(partial_latency),
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let badge = window
            .try_find("msg-stopped-badge-1")
            .expect("Stopped badge must render on Cancelled assistant message");
        assert_eq!(badge.label(), Some("Stopped"));

        let telemetry = window
            .try_find("msg-telemetry-1")
            .expect("telemetry strip must render on Cancelled assistant message");
        let telemetry_label = telemetry.label().unwrap_or_default();
        assert!(
            telemetry_label.contains("136ms"),
            "expected TTFT in telemetry, got: {telemetry_label}"
        );
        assert!(
            telemetry_label.contains("tok/s") && !telemetry_label.contains("0 tok/s"),
            "expected non-zero tok/s in telemetry, got: {telemetry_label}"
        );
        assert!(
            telemetry_label.contains("224 tok"),
            "expected partial token count in telemetry, got: {telemetry_label}"
        );

        // Session usage (active_path_usage) must include the cancelled turn's partial tokens.
        let session_usage = view
            .read(cx)
            .state()
            .active_tree
            .as_ref()
            .expect("active tree")
            .active_path_usage();
        assert_eq!(session_usage.output_tokens, 224);

        // Clicking Continue emits SendMessage anchored to the stopped assistant message.
        cmds.lock().unwrap().clear();
        assert!(window.try_find("msg-continue-1").is_some());
        window.click("msg-continue-1", cx);
        let emitted: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            AppCommand::SendMessage {
                conversation_id,
                parent_id,
                content,
                ..
            } if *conversation_id == conv_id
                && *parent_id == Some(asst_id)
                && content == "Continue"
        ));

        // 2) Even if a message has latency with 0 tok/s (e.g. cancelled before any output tokens),
        //    the UI must NEVER render "0 tok/s" and must not push 0.0 into token_rate_samples.
        let samples_before = view.read(cx).state().token_rate_samples.len();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: None,
                    latency: Some(ResponseLatency::from_metrics(136, 136, 0)),
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).state().token_rate_samples.len(),
            samples_before,
            "0 tok/s latency must not be pushed into token_rate_samples"
        );
        let zero_tps_telemetry = window
            .try_find("msg-telemetry-1")
            .expect("telemetry strip should still show TTFT");
        let zero_tps_label = zero_tps_telemetry.label().unwrap_or_default();
        assert_eq!(zero_tps_label, "136ms");
        assert!(!zero_tps_label.contains("0 tok/s"));

        // 3) Complete messages must NOT show the Stopped badge or Continue button.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: Some(partial_usage),
                    latency: Some(partial_latency),
                    status: MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("msg-stopped-badge-1").is_none());
        assert!(window.try_find("msg-continue-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn active_path_cache_branch_navigation_and_invalidation(cx: &mut TestAppContext) {
    let state = demo_showcase_state();
    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let initial_rebuilds = view.read(cx).state().active_path_cache_rebuilds();
        assert!(initial_rebuilds >= 1);

        // Rendering additional frames without tree mutations must not rebuild the cache.
        for _ in 0..5 {
            window.render_frame(cx);
        }
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            initial_rebuilds,
            "steady-state frames must reuse the cached active path"
        );

        // Demo showcase has a branched message with 3 siblings starting at 2/3 (index 1 of 3).
        let branched_row = view
            .read(cx)
            .state()
            .first_branched_row()
            .expect("demo showcase has a branched row");
        let node_before = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("branched node");
        assert_eq!(node_before.sibling_count, 3);
        assert_eq!(node_before.sibling_index, 1);
        assert!(node_before.prev_sibling_id.is_some());
        assert!(node_before.next_sibling_id.is_some());
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        // Switch to previous branch via UI click: cache must rebuild once and update sibling metadata.
        window.click("branch-prev", cx);
        window.render_frame(cx);
        let rebuilds_after_prev = view.read(cx).state().active_path_cache_rebuilds();
        assert_eq!(rebuilds_after_prev, initial_rebuilds + 1);
        let node_prev = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("prev sibling node");
        assert_eq!(node_prev.sibling_index, 0);
        assert_eq!(node_prev.sibling_count, 3);
        assert_eq!(node_prev.prev_sibling_id, None);
        assert_eq!(node_prev.next_sibling_id, Some(node_before.message_id));
        assert_eq!(window.find("branch-counter").label(), Some("1/3"));

        // Switch back to next branch via UI click: cache must rebuild once and restore 2/3.
        window.click("branch-next", cx);
        window.render_frame(cx);
        let rebuilds_after_next = view.read(cx).state().active_path_cache_rebuilds();
        assert_eq!(rebuilds_after_next, rebuilds_after_prev + 1);
        let node_next = view
            .read(cx)
            .state()
            .active_path_node(branched_row)
            .expect("next sibling node");
        assert_eq!(node_next.message_id, node_before.message_id);
        assert_eq!(node_next.sibling_index, 1);
        assert_eq!(node_next.sibling_count, 3);
        assert_eq!(node_next.prev_sibling_id, Some(node_prev.message_id));
        assert_eq!(node_next.next_sibling_id, node_before.next_sibling_id);
        assert_eq!(window.find("branch-counter").label(), Some("2/3"));

        // Approving the primary pending tool call must invalidate the cached first pending call.
        assert!(view.read(cx).state().first_pending_tool_call().is_some());
        window.click("mcp-approve-btn", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().first_pending_tool_call(), None);
        assert!(
            cmds.lock()
                .unwrap()
                .iter()
                .any(|c| matches!(c, AppCommand::ApproveToolCall { .. }))
        );

        // Subsequent steady-state frames must again perform zero cache rebuilds.
        let rebuilds_after_approve = view.read(cx).state().active_path_cache_rebuilds();
        for _ in 0..3 {
            window.render_frame(cx);
        }
        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_after_approve
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn ten_thousand_message_multi_frame_render_budget_and_zero_cache_rebuilds(cx: &mut TestAppContext) {
    let state_10k = benchmark_10k_state();
    assert_eq!(state_10k.active_message_count(), 10_000);

    let (handle, view, _) = mount_window(cx, state_10k);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let scroller = view.read(cx).scroller().clone();
        assert_eq!(scroller.read(cx).item_count(), 10_000);

        let rebuilds_after_warmup = view.read(cx).state().active_path_cache_rebuilds();
        let frame_targets = [
            0usize, 500, 1_500, 3_000, 4_500, 6_000, 7_500, 9_000, 9_990, 5_000, 2_000, 100,
        ];
        let mut frame_ms = Vec::with_capacity(frame_targets.len());

        for &target in &frame_targets {
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(target, cx));
            });
            let start = Instant::now();
            window.render_frame(cx);
            frame_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }

        assert_eq!(
            view.read(cx).state().active_path_cache_rebuilds(),
            rebuilds_after_warmup,
            "rendering {} frames on a 10k thread must not rebuild the active-path cache",
            frame_targets.len()
        );

        frame_ms.sort_by(|a, b| a.total_cmp(b));
        let p50_ms = frame_ms[frame_ms.len() / 2];
        #[cfg(debug_assertions)]
        let max_p50_ms = 2_500.0;
        #[cfg(not(debug_assertions))]
        let max_p50_ms = 50.0;
        assert!(
            p50_ms < max_p50_ms,
            "10k thread multi-frame render p50 exceeded budget: {p50_ms:.2} ms (budget {max_p50_ms:.1} ms, samples: {frame_ms:?})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn tool_output_collapsed_skips_cache_and_expanded_caps_preview(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Tool output perf");
    let conv_id = conv.id;
    let user_msg = Message::user(conv_id, None, "Read big file");
    let mut asst_msg = Message::assistant(
        conv_id,
        Some(user_msg.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Done reading file.",
        MessageStatus::Complete,
    );
    let mut tc = ToolCallRecord::pending("fs", "read_file", json!({"path": "big.log"}));
    tc.approval = ToolApprovalState::Approved;
    // 64 KiB multi-byte UTF-8 tool output (4x the 16 KiB expanded preview cap).
    let big_output = "🚀log-entry\n".repeat(4_800);
    assert!(
        big_output.len()
            > shale_ui::views::tool_output_preview::MAX_EXPANDED_OUTPUT_PREVIEW_BYTES * 2
    );
    tc.output = Some(shale_core::ToolCallOutput {
        content: big_output,
        is_error: false,
        structured_content: None,
    });
    asst_msg.tool_calls.push(tc);

    let tree = ConversationTree::from_messages(conv, vec![user_msg, asst_msg])
        .expect("build conversation tree");
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);

        // Collapsed frame must never build or cache a preview of the 64 KiB output.
        assert_eq!(
            view.read(cx).cached_tool_output_preview_count(),
            0,
            "collapsed tool output must not allocate or cache a preview"
        );
        assert!(window.try_find(("mcp-out-scroll", 16usize)).is_none());

        // Expand the output via the real toggle button and render.
        window.click(("mcp-out-toggle", 16usize), cx);
        window.render_frame(cx);

        assert_eq!(
            view.read(cx).cached_tool_output_preview_count(),
            1,
            "expanding tool output must populate the SharedString preview cache"
        );
        let preview_label = window
            .find(("mcp-out-scroll", 16usize))
            .label()
            .expect("expanded output box exposes preview text")
            .to_string();
        assert!(
            preview_label.len()
                <= shale_ui::views::tool_output_preview::MAX_EXPANDED_OUTPUT_PREVIEW_BYTES,
            "expanded preview must be capped at MAX_EXPANDED_OUTPUT_PREVIEW_BYTES, got {} bytes",
            preview_label.len()
        );
        assert!(
            window.try_find(("mcp-out-truncated", 16usize)).is_some(),
            "truncated expanded output must show a truncation notice"
        );
        assert!(
            window.try_find(("mcp-out-copy", 16usize)).is_some(),
            "truncated expanded output must offer a Copy full output action"
        );

        // Re-rendering keeps the single cached entry without rebuilding.
        window.render_frame(cx);
        assert_eq!(view.read(cx).cached_tool_output_preview_count(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn streaming_caret_appears_during_active_streaming_and_clears_on_complete(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let conv = shale_core::Conversation::new("Streaming Caret Test");
    let conv_id = conv.id;
    let user = shale_core::Message::user(conv_id, None, "Explain springs");
    let asst = shale_core::Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "Streaming token",
        shale_core::MessageStatus::Streaming,
    );
    let assistant_id = asst.id;
    let tree = shale_core::ConversationTree::from_messages(conv, vec![user, asst])
        .expect("valid conversation tree");
    state.active_tree = Some(tree);

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // 1. Thread streaming caret appears while streaming and disappears on StreamFinished.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamDelta {
                    conversation_id: conv_id,
                    message_id: assistant_id,
                    text_delta: " output".into(),
                    reasoning_delta: None,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let thread_caret_id =
            gpui_kit::SharedString::from(format!("stream-caret-msg-{}", assistant_id.as_uuid()));
        assert!(
            window.try_find(thread_caret_id.clone()).is_some(),
            "expected streaming caret while assistant message is streaming"
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: assistant_id,
                    usage: None,
                    latency: None,
                    status: shale_core::MessageStatus::Complete,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(
            window.try_find(thread_caret_id).is_none(),
            "streaming caret must disappear once stream completes"
        );

        // 2. Quick Ask streaming caret appears during active Quick Ask stream and clears on completion.
        view.update(cx, |v, cx| {
            v.state_mut().quick_ask_open = true;
            v.state_mut().quick_ask.is_streaming = true;
            v.state_mut().quick_ask.response = "Quick answer…".into();
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-quick-ask").is_some(),
            "expected streaming caret in Quick Ask while streaming"
        );

        view.update(cx, |v, cx| {
            v.state_mut().quick_ask.is_streaming = false;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-quick-ask").is_none(),
            "Quick Ask streaming caret must disappear once streaming stops"
        );

        // 3. Arena column stagger entrance + Arena streaming caret (and reduced_motion compatibility).
        window.click("mode-arena", cx);
        window.render_frame(cx);
        assert!(window.try_find("shale-arena-view").is_some());

        view.update(cx, |v, cx| {
            if let Some(sess) = v.state_mut().arena_session.as_mut()
                && let Some(col) = sess.columns.first_mut()
            {
                col.status = shale_core::MessageStatus::Streaming;
                col.content = "Arena streaming chunk".into();
            }
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("stream-caret-arena-0").is_some(),
            "expected streaming caret in actively streaming Arena column"
        );

        // Switching to reduced_motion keeps the static caret visible and snaps column stagger cleanly.
        view.update(cx, |v, cx| {
            v.state_mut().reduced_motion = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("stream-caret-arena-0").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn composer_followup_during_compaction_defers_parent_resolution_to_engine(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let conv = shale_core::Conversation::new("Compacting Thread");
    let conv_id = conv.id;
    let u1 = shale_core::Message::user(conv_id, None, "Long earlier prompt");
    let a1 = shale_core::Message::assistant(
        conv_id,
        Some(u1.id),
        shale_core::ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Long earlier reply",
        shale_core::MessageStatus::Complete,
    );
    let tree = shale_core::ConversationTree::from_messages(conv, vec![u1, a1.clone()])
        .expect("build conversation tree");
    state.active_tree = Some(tree);
    state.rebuild_active_path_cache();
    state.begin_compaction(conv_id);

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Follow-up sent while compacting", window, cx);
        });
        window.render_frame(cx);
        commands.lock().unwrap().clear();

        window.click("composer-send-btn", cx);
        let emitted: Vec<AppCommand> = commands.lock().unwrap().drain(..).collect();
        assert_eq!(emitted.len(), 1);
        assert!(
            matches!(
                &emitted[0],
                AppCommand::SendMessage {
                    conversation_id,
                    parent_id: None,
                    content,
                    ..
                } if *conversation_id == conv_id && content == "Follow-up sent while compacting"
            ),
            "ordinary composer follow-ups must defer parent_id (None) to the engine instead of snapshotting pre-compaction leaf {:?}, got {:?}",
            a1.id,
            emitted[0]
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn active_citation_eviction_remeasures_both_evicted_and_incoming_scroller_rows(
    cx: &mut TestAppContext,
) {
    let total_turns = shale_ui::MAX_CACHED_MESSAGE_CITATIONS + 1;
    let conv = Conversation::new("Long RAG Thread");
    let conv_id = conv.id;
    let mut messages = Vec::with_capacity(total_turns * 2);
    let mut assistant_ids = Vec::with_capacity(total_turns);
    let mut parent = None;
    for turn in 0..total_turns {
        let user = Message::user(conv_id, parent, format!("Question {turn}"));
        let user_id = user.id;
        let assistant = Message::assistant(
            conv_id,
            Some(user_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            format!("Grounded answer {turn} [1]."),
            MessageStatus::Complete,
        );
        let assistant_id = assistant.id;
        parent = Some(assistant_id);
        messages.push(user);
        messages.push(assistant);
        assistant_ids.push(assistant_id);
    }
    let tree = ConversationTree::from_messages(conv, messages).expect("rag tree");

    let mut state = shale_ui::ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    // Populate citations for the first MAX_CACHED_MESSAGE_CITATIONS (256) assistant rows and
    // expand the Sources drawer on the oldest cited row (row 1) with enough entries to make
    // its expanded height substantially taller than its un-cited height.
    for (ix, &msg_id) in assistant_ids[..shale_ui::MAX_CACHED_MESSAGE_CITATIONS]
        .iter()
        .enumerate()
    {
        let citation_count = if ix == 0 { 8 } else { 1 };
        let citations = (1..=citation_count)
            .map(|c_ix| shale_core::KnowledgeCitation {
                citation_index: c_ix,
                folder_id: "docs".into(),
                folder_name: "docs".into(),
                relative_path: format!("notes/source-{ix}-{c_ix}.md"),
                start_line: 10 * c_ix,
                end_line: 10 * c_ix + 12,
                excerpt: format!(
                    "Detailed retrieved excerpt #{c_ix} for turn {ix} covering virtual list row invalidation."
                ),
                score: 0.94, url: None,
            })
            .collect();
        state.apply_core_event(CoreEvent::KnowledgeCitationsLoaded {
            conversation_id: conv_id,
            message_id: msg_id,
            citations,
        });
    }
    let oldest_id = assistant_ids[0];
    let incoming_id = *assistant_ids.last().expect("257th assistant");
    let oldest_row = state.active_row_index(oldest_id).expect("oldest row");
    let incoming_row = state.active_row_index(incoming_id).expect("incoming row");
    assert_eq!(oldest_row, 1);
    assert_eq!(incoming_row, total_turns * 2 - 1);
    state.expanded_sources.insert(oldest_id);

    let (handle, view, _) = mount_window(cx, state);

    let (row1_height_before, incoming_height_before, thread_center) = cx
        .update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();

            // 1. Measure row 1 at the top with its expanded Sources drawer open.
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(0, cx));
            });
            window.render_frame(cx);
            assert!(
                window.try_find("sources-drawer-panel").is_some(),
                "oldest cited row should render its expanded Sources drawer before eviction"
            );
            let row1_height_before: f32 = window
                .find(("msg-row", oldest_row))
                .bounds()
                .size
                .height
                .into();
            let thread_center = window.find("shale-thread-pane").bounds().center();

            // 2. Scroll to the 257th assistant row and measure it before citations arrive.
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            assert!(
                window
                    .try_find(("sources-drawer-toggle", incoming_row))
                    .is_none(),
                "257th row should not show Sources before citations arrive"
            );
            let incoming_height_before: f32 = window
                .find(("msg-row", incoming_row))
                .bounds()
                .size
                .height
                .into();

            // 3. Position the viewport at row 2 so row 1 sits above the viewport in leading
            // overdraw with its tall expanded height cached in the scroller's SumTree.
            scroller.update(cx, |s, cx| {
                assert!(s.scroll_to_item(oldest_row + 1, cx));
            });
            window.render_frame(cx);
            assert_eq!(
                scroller.read(cx).logical_scroll_top().item_ix,
                oldest_row + 1
            );

            // 4. Deliver the 257th citation via ShaleRootView::apply_core_event, evicting row 1.
            // Both row 513 (incoming) and row 1 (evicted) must be invalidated in the scroller.
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::KnowledgeCitationsLoaded {
                        conversation_id: conv_id,
                        message_id: incoming_id,
                        citations: vec![shale_core::KnowledgeCitation {
                            citation_index: 1,
                            folder_id: "docs".into(),
                            folder_name: "docs".into(),
                            relative_path: "notes/incoming-257.md".into(),
                            start_line: 1,
                            end_line: 20,
                            excerpt:
                                "Incoming 257th citation that evicts the oldest active citation."
                                    .into(),
                            score: 0.96,
                            url: None,
                        }],
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);

            (row1_height_before, incoming_height_before, thread_center)
        })
        .unwrap();

    // 5. Wheel-scroll up from row 2 by ~60% of row 1's old expanded height.
    // Because row 1 was invalidated in the scroller and remeasured in leading overdraw at its
    // much shorter un-cited height, this scroll crosses all of row 1 and lands on row 0; if
    // row 1's stale expanded height remained cached, scrolling up would stay stuck inside row 1.
    let mut vcx = gpui_kit::VisualTestContext::from_window(handle.into(), cx);
    vcx.simulate_event(gpui::ScrollEvent {
        position: thread_center,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(row1_height_before * 0.6))),
        ..Default::default()
    });

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        window.render_frame(cx);

        let after_scroll_up = scroller.read(cx).logical_scroll_top();
        assert_eq!(
            after_scroll_up.item_ix, 0,
            "scrolling up from row 2 must clear collapsed row 1 (stale cached height would stay on row 1; got {after_scroll_up:?}, row1_height_before={row1_height_before})"
        );
        assert!(
            window.try_find("sources-drawer-panel").is_none(),
            "evicted oldest row must no longer render its expanded Sources drawer"
        );
        assert!(
            window.try_find("sources-drawer-toggle").is_none(),
            "evicted oldest row must no longer render its Sources toggle"
        );
        let row1_height_after: f32 =
            window.find(("msg-row", oldest_row)).bounds().size.height.into();
        assert!(
            row1_height_after < row1_height_before * 0.5,
            "evicted row 1 must shrink substantially after scroller remeasurement (before={row1_height_before}, after={row1_height_after})"
        );

        // 6. Scroll to the bottom and verify the incoming 257th row change also reached the scroller.
        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        window.render_frame(cx);
        assert!(
            window
                .try_find(("sources-drawer-toggle", incoming_row))
                .is_some(),
            "257th row should render Sources toggle after KnowledgeCitationsLoaded"
        );
        let incoming_height_after: f32 = window
            .find(("msg-row", incoming_row))
            .bounds()
            .size
            .height
            .into();
        assert!(
            incoming_height_after > incoming_height_before,
            "incoming 257th row must grow after scroller remeasurement (before={incoming_height_before}, after={incoming_height_after})"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn message_header_timestamps_render_in_local_timezone_and_preserve_utc(cx: &mut TestAppContext) {
    use chrono::{FixedOffset, TimeZone as _, Utc};

    let ts_user = Utc.with_ymd_and_hms(2026, 12, 19, 17, 46, 0).unwrap();
    let ts_complete = Utc.with_ymd_and_hms(2026, 12, 19, 20, 45, 0).unwrap();
    let ts_streaming = Utc.with_ymd_and_hms(2026, 12, 20, 2, 15, 0).unwrap();

    let build_tree = || {
        let mut conv = Conversation::new("Timezone check");
        let conv_id = conv.id;

        let mut u1 = Message::user(conv_id, None, "Hi");
        u1.created_at = ts_user;
        let u1_id = u1.id;

        let mut a1 = Message::assistant(
            conv_id,
            Some(u1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Hello there.",
            MessageStatus::Complete,
        );
        a1.created_at = ts_complete;
        let a1_id = a1.id;

        let mut a2 = Message::assistant(
            conv_id,
            Some(a1_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            "Still streaming...",
            MessageStatus::Streaming,
        );
        a2.created_at = ts_streaming;
        conv.active_leaf = Some(a2.id);

        ConversationTree::from_messages(conv, vec![u1, a1, a2]).expect("valid tree")
    };

    let ist = FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("UTC+05:30");
    let nst = FixedOffset::west_opt(3 * 3600 + 30 * 60).expect("UTC-03:30");

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(build_tree());
    state.timestamp_offset = Some(ist);

    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // 1. Asia/Kolkata (+05:30): fractional-hour offset + forward midnight rollover.
        assert_eq!(window.find("msg-timestamp-0").label(), Some("23:16"));
        assert_eq!(window.find("msg-timestamp-1").label(), Some("02:15"));
        assert_eq!(window.find("msg-timestamp-2").label(), Some("07:45"));

        // Stored timestamps remain untouched UTC instants.
        let stored: Vec<_> = view
            .read(cx)
            .state()
            .active_messages()
            .iter()
            .map(|m| m.created_at)
            .collect();
        assert_eq!(stored, vec![ts_user, ts_complete, ts_streaming]);

        // 2. Reopening the conversation via ConversationLoaded preserves UTC storage and
        //    continues rendering local timestamps.
        let reopened_tree = build_tree();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(reopened_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(window.find("msg-timestamp-0").label(), Some("23:16"));
        assert_eq!(window.find("msg-timestamp-1").label(), Some("02:15"));
        assert_eq!(window.find("msg-timestamp-2").label(), Some("07:45"));

        // 3. Negative fractional-hour offset (-03:30) crosses midnight backward (02:15 -> 22:45).
        view.update(cx, |v, cx| {
            v.state_mut().timestamp_offset = Some(nst);
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(window.find("msg-timestamp-0").label(), Some("14:16"));
        assert_eq!(window.find("msg-timestamp-1").label(), Some("17:15"));
        assert_eq!(window.find("msg-timestamp-2").label(), Some("22:45"));

        // 4. Default production path (timestamp_offset = None) renders chrono::Local.
        view.update(cx, |v, cx| {
            v.state_mut().timestamp_offset = None;
            cx.notify();
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("msg-timestamp-0").label(),
            Some(shale_ui::format_message_timestamp_local(ts_user).as_str())
        );
        assert_eq!(
            window.find("msg-timestamp-1").label(),
            Some(shale_ui::format_message_timestamp_local(ts_complete).as_str())
        );
        assert_eq!(
            window.find("msg-timestamp-2").label(),
            Some(shale_ui::format_message_timestamp_local(ts_streaming).as_str())
        );

        // 5. Hiding timestamps removes all timestamp elements from message headers.
        view.update(cx, |v, cx| {
            v.state_mut().show_timestamps = false;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(window.try_find("msg-timestamp-0").is_none());
        assert!(window.try_find("msg-timestamp-1").is_none());
        assert!(window.try_find("msg-timestamp-2").is_none());
    })
    .unwrap();
}

/// Builds a prompt with a finished reply (viewed) and a regenerated sibling still streaming.
fn viewing_old_reply_while_sibling_streams() -> (
    shale_ui::ShaleUiState,
    shale_core::ConversationId,
    shale_core::MessageId,
    shale_core::MessageId,
) {
    let conv = Conversation::new("Compare replies");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let prompt_id = tree
        .insert_message(Message::user(conv_id, None, "Explain ownership"))
        .expect("insert prompt");
    let mut insert_reply = |text: &str, status| {
        tree.insert_message(Message::assistant(
            conv_id,
            Some(prompt_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            text,
            status,
        ))
        .expect("insert reply")
    };
    let old_id = insert_reply("Old answer", MessageStatus::Complete);
    let live_id = insert_reply("New ans", MessageStatus::Streaming);
    tree.switch_to_branch(old_id).expect("view old reply");
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);
    (state, conv_id, old_id, live_id)
}

#[gpui_kit::test]
fn sibling_counter_marks_reply_generating_on_another_branch(cx: &mut TestAppContext) {
    let (state, conv_id, _, live_id) = viewing_old_reply_while_sibling_streams();
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("branch-counter").label(), Some("1/2"));
        assert_eq!(
            window.find("branch-generating").label(),
            Some("generating…")
        );
        assert_eq!(
            window.find("composer-stop-btn").label(),
            Some("Stop generation"),
            "Stop must stay reachable while another branch generates"
        );

        // On the streaming branch the message itself shows progress, so the marker goes away.
        window.click("branch-next", cx);
        window.render_frame(cx);
        assert_eq!(window.find("branch-counter").label(), Some("2/2"));
        assert!(window.try_find("branch-generating").is_none());

        window.click("branch-prev", cx);
        window.render_frame(cx);
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::ToolApprovalRequested {
                    conversation_id: conv_id,
                    message_id: live_id,
                    tool_call: ToolCallRecord::pending("fs", "read", serde_json::json!({})),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("branch-generating").label(),
            Some("approval needed")
        );

        window.click("composer-stop-btn", cx);
        view.update(cx, |root, cx| {
            root.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: live_id,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Cancelled,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert!(window.try_find("branch-generating").is_none());
        assert!(window.try_find("composer-stop-btn").is_none());
    })
    .unwrap();

    assert!(commands.lock().unwrap().iter().any(|cmd| matches!(
        cmd,
        AppCommand::StopGeneration { conversation_id, message_id }
            if *conversation_id == conv_id && *message_id == Some(live_id)
    )));
}

/// Mounts a chat whose row 1 is an assistant reply that is still streaming `content`.
fn mount_streaming_reply(
    cx: &mut TestAppContext,
    content: &str,
) -> (
    gpui_kit::WindowHandle<gpui_kit::component::Root>,
    gpui_kit::Entity<shale_ui::ShaleRootView>,
    shale_core::ConversationId,
    shale_core::MessageId,
) {
    let mut tree = ConversationTree::new(Conversation::new("Streaming rich blocks"));
    let conversation_id = tree.conversation().id;
    let user_id = tree
        .insert_message(Message::user(conversation_id, None, "Go"))
        .expect("user message");
    let reply_id = tree
        .insert_message(Message::assistant(
            conversation_id,
            Some(user_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-6",
            content,
            MessageStatus::Streaming,
        ))
        .expect("assistant message");
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    state.active_tree = Some(tree);
    let (handle, view, _) = mount_window(cx, state);
    (handle, view, conversation_id, reply_id)
}

#[gpui_kit::test]
fn unclosed_math_and_mermaid_cards_stop_streaming_when_the_reply_stops(cx: &mut TestAppContext) {
    // Each case: partial reply, card id, label while streaming, label parts after the stop.
    let cases: [(&str, &str, &str, &[&str]); 5] = [
        (
            "```mermaid\nflowchart TD\n    A[Start] --> B[Fin",
            "mermaid-card-r1-b0",
            "Mermaid · streaming",
            &["flowchart · TD", "2 nodes · 1 edges · unterminated"],
        ),
        (
            "```mermaid\ngantt\n    title Pl",
            "mermaid-card-r1-b0",
            "Mermaid · streaming",
            &["Mermaid · unterminated"],
        ),
        (
            "$$\\alpha + \\beta",
            "math-card-r1-b0",
            "Math · streaming: \\alpha + \\beta",
            &["Math · unterminated: ", "α"],
        ),
        (
            "$$$ is a lot\n\nof money",
            "math-card-r1-b0",
            "Math · streaming: $ is a lot\n\nof money",
            // Prose after a stray `$$` keeps its spaces and line breaks.
            &["Math · unterminated: $ is a lot\n\nof money"],
        ),
        (
            "$$ is a lot",
            "math-card-r1-b0",
            "Math · streaming: is a lot",
            &["Math · unterminated: is a lot"],
        ),
    ];

    for (content, card_id, streaming_label, stopped_parts) in cases {
        let (handle, view, conversation_id, message_id) = mount_streaming_reply(cx, content);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find(card_id).label(), Some(streaming_label));

            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        usage: None,
                        latency: None,
                        status: MessageStatus::Cancelled,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let card = window.find(card_id);
            let label = card.label().expect("card label");
            assert!(!label.contains("streaming"), "{label:?}");
            for part in stopped_parts {
                assert!(label.contains(part), "{label:?} must contain {part:?}");
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn text_after_an_unclosed_block_stays_readable_when_the_reply_ends(cx: &mut TestAppContext) {
    let mermaid =
        "sequenceDiagram\n    Alice->>Bob: Hello\n\nBob must be online before Alice sends.";
    let formula = r"\alpha + \beta";
    let prose = "E = mc^2\nHere m is the mass and c is the speed of light in a vacuum.";
    // Each case: reply, id and label of the element that shows the whole source.
    let cases = [
        (
            format!("```mermaid\n{mermaid}"),
            "source-mermaid-r1-b0",
            mermaid.to_owned(),
        ),
        // Text behind the closing backticks keeps the fence open.
        (
            format!("```mermaid\n{mermaid}\n``` Done."),
            "source-mermaid-r1-b0",
            format!("{mermaid}\n``` Done."),
        ),
        (
            format!("$$\n{formula}"),
            "source-math-r1-b0",
            formula.to_owned(),
        ),
        // Prose is not typeset, so the card itself shows the source.
        (
            format!("$$\n{prose}"),
            "math-card-r1-b0",
            format!("Math · unterminated: {prose}"),
        ),
        (
            "$$ = process ID of the current shell".to_owned(),
            "math-card-r1-b0",
            "Math · unterminated: = process ID of the current shell".to_owned(),
        ),
    ];
    for (content, id, expected) in cases {
        let (handle, view, conversation_id, message_id) = mount_streaming_reply(cx, &content);
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        usage: None,
                        latency: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let shown = window.find(id);
            assert_eq!(shown.label(), Some(expected.as_str()), "{content:?}");
            let height: f32 = shown.bounds().size.height.into();
            assert!(height > 0., "{content:?}");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn first_formula_in_a_long_streaming_reply_does_not_blank_the_body(cx: &mut TestAppContext) {
    // Above gpui-kit's 4 KiB synchronous parse limit a new TextView state lays out an
    // empty document until its background parse lands.
    let prose = "A sentence of ordinary prose that wraps across the row. ".repeat(100);
    assert!(prose.len() > 5_000);

    // Inline math rewrites the first chunk; a display card adds a sibling after it.
    for delta in ["Then $x$ follows.", "\n\n$$x + 1$$\n"] {
        let (handle, view, conversation_id, message_id) = mount_streaming_reply(cx, &prose);
        cx.update_window(handle.into(), |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let row_height = |window: &gpui_kit::Window| -> f32 {
                window.find(("msg-row", 1usize)).bounds().size.height.into()
            };
            let before = row_height(window);
            assert!(before > 200., "prose must be laid out first: {before}");

            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamDelta {
                        conversation_id,
                        message_id,
                        text_delta: delta.into(),
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
            });
            // No background task runs inside this closure, so this is the frame that
            // used to be blank.
            window.render_frame(cx);
            let after = row_height(window);
            assert!(
                after >= before - 1.,
                "row collapsed from {before} to {after} on {delta:?}"
            );
        })
        .unwrap();
    }
}
