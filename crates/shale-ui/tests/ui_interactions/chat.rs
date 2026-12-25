use super::helpers::*;
use super::*;

/// What a card says. The formula of a math card is a text of its own inside the card, because
/// it can be too long for a name.
fn math_card_text(window: &gpui_kit::Window, card_id: &'static str) -> Option<String> {
    let name = window.find(card_id).label()?.to_owned();
    let Some(suffix) = card_id.strip_prefix("math-card-") else {
        return Some(name);
    };
    let formula = window.find(gpui_kit::SharedString::from(format!(
        "math-scroll-{suffix}"
    )));
    Some(format!(
        "{}: {}",
        name.replace("Math formula", "Math"),
        formula.label()?
    ))
}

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
fn empty_state_submit_hands_the_message_over_at_once_and_opens_its_conversation(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_window(cx, shale_ui::ShaleUiState::default());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().active_tree.is_none());

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Explain Rust Pin<T> invariants", window, cx);
        });
        window.render_frame(cx);

        // Send with no persisted conversation creates it and sends the message in one command,
        // so that no message waits in the UI, where quitting would lose it.
        window.click("composer-send-btn", cx);
        let (create_req_id, started_id) = {
            let cmds = commands.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "must not emit SendMessage with an unpersisted phantom ConversationId"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::StartConversation {
                        request_id: Some(request_id),
                        conversation_id,
                        content,
                        ..
                    } if content == "Explain Rust Pin<T> invariants" => {
                        Some((*request_id, *conversation_id))
                    }
                    _ => None,
                })
                .expect("StartConversation with the message")
        };

        // The window opens the conversation, and nothing is sent a second time.
        commands.lock().unwrap().clear();
        let mut persisted_conv = shale_core::Conversation::new("Explain Rust Pin<T> invariants");
        persisted_conv.id = started_id;
        let persisted_tree = shale_core::ConversationTree::new(persisted_conv);
        view.update(cx, |v, cx| {
            v.state_mut().multi_window_scoped = true;
            v.apply_core_event(
                CoreEvent::ConversationCreated {
                    request_id: Some(create_req_id),
                    tree: Box::new(persisted_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let active_id = view
            .read(cx)
            .state()
            .active_tree
            .as_ref()
            .map(|tree| tree.conversation().id);
        assert_eq!(active_id, Some(started_id));
        assert!(!commands.lock().unwrap().iter().any(|c| matches!(
            c,
            AppCommand::SendMessage { .. } | AppCommand::StartConversation { .. }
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
            math_card_text(window, "math-card-r2-b1").as_deref(),
            Some("Math: P(A ∣ B) = 1/2 (1)")
        );
        assert_eq!(
            math_card_text(window, "math-card-r2-b3").as_deref(),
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

    // The card of a custom endpoint is only known if the chat continues with this model.
    use_custom_model(&mut state, "gpt-4o");
    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        // 1) Finish stream as Cancelled with partial usage & positive tok/s.
        let partial_usage = TokenUsage {
            input_tokens: 0,
            output_tokens: 224,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        };
        let partial_latency = ResponseLatency::from_metrics(136, 3_200, 224);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::StreamFinished {
                    conversation_id: conv_id,
                    message_id: asst_id,
                    usage: Some(partial_usage),
                    latency: Some(partial_latency),
                    pricing: None,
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

        // Clicking Continue resumes the stopped message instead of sending a user turn.
        cmds.lock().unwrap().clear();
        assert!(window.try_find("msg-continue-1").is_some());
        window.click("msg-continue-1", cx);
        let emitted: Vec<AppCommand> = cmds.lock().unwrap().drain(..).collect();
        assert_eq!(emitted.len(), 1);
        assert!(matches!(
            &emitted[0],
            AppCommand::ContinueReply {
                conversation_id,
                assistant_message_id,
                ..
            } if *conversation_id == conv_id && *assistant_message_id == asst_id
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
                    pricing: None,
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
                    pricing: None,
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
fn truncated_reply_shows_notice_and_continue_only_while_it_is_the_last_message(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    let conv = Conversation::new("Truncated Reply Test");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Write an essay.");
    let asst = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4o",
        "The sea is a vast bo",
        MessageStatus::Streaming,
    );
    let asst_id = asst.id;
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, asst]).expect("valid tree"));
    // The card of a custom endpoint is only known if the chat continues with this model.
    use_custom_model(&mut state, "gpt-4o");
    let (handle, view, cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let apply = |event: CoreEvent, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
        };
        let finished = |status| CoreEvent::StreamFinished {
            conversation_id: conv_id,
            message_id: asst_id,
            usage: None,
            latency: None,
            pricing: None,
            status,
        };
        let truncated = MessageStatus::EndedEarly(StopReason::OutputLimit);
        apply(finished(truncated.clone()), window, cx);
        let notice = window
            .try_find("msg-ended-early-1")
            .expect("truncated reply must show a notice");
        assert_eq!(notice.label(), Some("Stopped: output limit reached"));
        assert!(window.try_find("msg-stopped-badge-1").is_none());

        cmds.lock().unwrap().clear();
        window.click("msg-continue-1", cx);
        assert!(matches!(
            cmds.lock().unwrap().as_slice(),
            [AppCommand::ContinueReply { assistant_message_id, .. }]
                if *assistant_message_id == asst_id
        ));

        // The engine's empty delta puts the row back into its streaming state.
        let resume = CoreEvent::StreamDelta {
            conversation_id: conv_id,
            message_id: asst_id,
            text_delta: String::new(),
            reasoning_delta: None,
        };
        apply(resume, window, cx);
        assert!(view.read(cx).state().is_streaming());
        assert!(window.try_find("msg-ended-early-1").is_none());
        assert!(window.try_find("msg-continue-1").is_none());

        // After a follow-up the notice stays, but the text can no longer change.
        apply(finished(truncated), window, cx);
        let follow_up = CoreEvent::MessageAdded {
            conversation_id: conv_id,
            message: Box::new(Message::user(conv_id, Some(asst_id), "Go on")),
        };
        apply(follow_up, window, cx);
        assert!(window.try_find("msg-ended-early-1").is_some());
        assert!(window.try_find("msg-continue-1").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn tool_round_progress_and_round_limit_continue_button(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    state.max_tool_rounds = 4;
    let conv = Conversation::new("Tool loop");
    let conv_id = conv.id;
    let user_msg = Message::user(conv_id, None, "Read every file in the directory.");
    let asst_msg = Message::assistant(
        conv_id,
        Some(user_msg.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-6",
        "Reading files…",
        MessageStatus::Streaming,
    );
    let asst_id = asst_msg.id;
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user_msg, asst_msg]).expect("valid tree"));

    let (handle, view, cmds) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let apply = |event: CoreEvent, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
            window.render_frame(cx);
        };

        apply(
            CoreEvent::ToolRoundProgress {
                conversation_id: conv_id,
                message_id: asst_id,
                round: 2,
                max_rounds: 4,
            },
            window,
            cx,
        );
        let badge = window
            .try_find("tool-round-badge-1")
            .expect("streaming tool round badge must render");
        assert_eq!(badge.label(), Some("Tool round 2/4"));

        apply(
            CoreEvent::StreamFinished {
                conversation_id: conv_id,
                message_id: asst_id,
                usage: None,
                latency: None,
                pricing: None,
                status: MessageStatus::EndedEarly(StopReason::ToolRoundLimit {
                    limit: 4,
                    skipped_calls: 2,
                }),
            },
            window,
            cx,
        );
        assert!(window.try_find("tool-round-badge-1").is_none());
        let notice = window
            .try_find("msg-ended-early-1")
            .expect("round limit notice must render");
        assert_eq!(
            notice.label(),
            Some("Stopped: tool round limit reached (4); 2 tool calls were not executed")
        );
        let continue_btn = window
            .try_find("msg-continue-1")
            .expect("Continue button must render on ToolRoundLimit");
        assert_eq!(continue_btn.label(), Some("Continue (4 more rounds)"));

        // Singular grammar when the configured batch size is 1.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::PreferencesLoaded {
                    preferences: shale_core::AppPreferences {
                        max_tool_rounds: 1,
                        ..shale_core::AppPreferences::default()
                    },
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(
            window.find("msg-continue-1").label(),
            Some("Continue (1 more round)")
        );

        cmds.lock().unwrap().clear();
        window.click("msg-continue-1", cx);
        assert!(matches!(
            cmds.lock().unwrap().as_slice(),
            [AppCommand::ContinueReply { assistant_message_id, .. }]
                if *assistant_message_id == asst_id
        ));

        // Empty StreamDelta puts the row back into streaming state without losing text.
        apply(
            CoreEvent::StreamDelta {
                conversation_id: conv_id,
                message_id: asst_id,
                text_delta: String::new(),
                reasoning_delta: None,
            },
            window,
            cx,
        );
        assert!(view.read(cx).state().is_streaming());
        assert!(window.try_find("msg-ended-early-1").is_none());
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
        parts: Vec::new(),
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
fn tool_images_render_inline_and_bad_images_say_why(cx: &mut TestAppContext) {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(60, 40, image::Rgba([200, 30, 30, 255]))
        .write_to(&mut png, image::ImageFormat::Png)
        .expect("encode png");
    let png = png.into_inner();
    let good = shale_core::ToolImage::from_base64(&shale_core::encode_base64(&png)).expect("png");
    // Valid header, damaged pixel data.
    let damaged =
        shale_core::ToolImage::from_base64(&shale_core::encode_base64(&png[..40])).expect("png");
    // Stored data that was changed after it was first checked.
    let mut replaced = good.clone();
    replaced.data_base64 = "aGVsbG8=".into();

    let mut state = shale_ui::ShaleUiState::default();
    let conv = Conversation::new("Tool images");
    let user_msg = Message::user(conv.id, None, "Take a screenshot");
    let mut asst_msg = Message::assistant(
        conv.id,
        Some(user_msg.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Done.",
        MessageStatus::Complete,
    );
    let mut tc = ToolCallRecord::pending("browser", "screenshot", json!({}));
    let tc_id = tc.id;
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(shale_core::ToolCallOutput {
        content: good.placeholder(),
        is_error: false,
        structured_content: None,
        parts: [good, damaged, replaced]
            .into_iter()
            .map(shale_core::ToolOutputPart::Image)
            .collect(),
    });
    asst_msg.tool_calls.push(tc);
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user_msg, asst_msg]).expect("build tree"));

    let (handle, view, _) = mount_window(cx, state);
    let labels = |window: &mut gpui_kit::Window| -> Vec<String> {
        (0..3)
            .map(|ix| {
                let id = gpui_kit::SharedString::from(format!("mcp-out-image-{tc_id}-{ix}"));
                window.find(id).label().expect("tile label").to_string()
            })
            .collect()
    };
    let loading_height = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(
                labels(window)
                    .iter()
                    .all(|label| label.ends_with("loading"))
            );
            let id = gpui_kit::SharedString::from(format!("mcp-out-image-{tc_id}-0"));
            window.find(id).bounds().size
        })
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            labels(window),
            [
                "PNG image, 60 by 40 pixels",
                "Image not shown: the image data is damaged",
                "Image not shown: not a readable PNG, JPEG, WebP, or GIF image",
            ]
        );
        assert_eq!(view.read(cx).ready_tool_image_count(), 1);
        let id = gpui_kit::SharedString::from(format!("mcp-out-image-{tc_id}-0"));
        assert_eq!(window.find(id).bounds().size, loading_height);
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
                    pricing: None,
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

fn make_test_attachment(
    kind: shale_core::AttachmentKind,
    name: &str,
    mime: &str,
    body: &str,
) -> shale_core::Attachment {
    shale_core::Attachment {
        id: shale_core::AttachmentId::new(),
        kind,
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        size_bytes: body.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(body.as_bytes())),
        blob_sha256: None,
    }
}

fn run_concurrent_two_window_create_order_case(cx: &mut TestAppContext, deliver_b_first: bool) {
    let mut state_a = shale_ui::ShaleUiState::default();
    state_a.multi_window_scoped = true;
    state_a.accept_initial_conversation = false;

    let mut state_b = shale_ui::ShaleUiState::default();
    state_b.multi_window_scoped = true;
    state_b.accept_initial_conversation = false;

    let (handle_a, view_a, cmds_a) = mount_window(cx, state_a);
    let (handle_b, view_b, cmds_b) = mount_window(cx, state_b);

    let att_a1 = make_test_attachment(
        shale_core::AttachmentKind::File,
        "window_a.rs",
        "text/plain",
        "fn alpha() {}",
    );
    let att_a2 = make_test_attachment(
        shale_core::AttachmentKind::Image,
        "diagram_a.png",
        "image/png",
        "fake-png-a",
    );
    let att_b = make_test_attachment(
        shale_core::AttachmentKind::TextSnippet,
        "window_b.md",
        "text/markdown",
        "# Beta notes",
    );

    // Submit distinct first messages + attachments in both blank windows before either create resolves.
    let (req_a, conv_a_id) = cx
        .update_window(handle_a.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view_a.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value("Window A initial prompt", window, cx);
            });
            view_a.update(cx, |v, cx| {
                v.state_mut().composer_attachments = vec![att_a1.clone(), att_a2.clone()];
                cx.notify();
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);

            let cmds = cmds_a.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "Window A must not send before ConversationCreated arrives"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::StartConversation {
                        request_id: Some(request_id),
                        conversation_id,
                        ..
                    } => Some((*request_id, *conversation_id)),
                    _ => None,
                })
                .expect("Window A StartConversation must carry request_id")
        })
        .unwrap();

    let (req_b, conv_b_id) = cx
        .update_window(handle_b.into(), |_, window, cx| {
            window.render_frame(cx);
            let composer = view_b.read(cx).composer_input().clone();
            composer.update(cx, |s, cx| {
                s.set_value("Window B initial prompt", window, cx);
            });
            view_b.update(cx, |v, cx| {
                v.state_mut().composer_attachments = vec![att_b.clone()];
                cx.notify();
            });
            window.render_frame(cx);
            window.click("composer-send-btn", cx);

            let cmds = cmds_b.lock().unwrap();
            assert!(
                !cmds
                    .iter()
                    .any(|c| matches!(c, AppCommand::SendMessage { .. })),
                "Window B must not send before ConversationCreated arrives"
            );
            cmds.iter()
                .find_map(|c| match c {
                    AppCommand::StartConversation {
                        request_id: Some(request_id),
                        conversation_id,
                        ..
                    } => Some((*request_id, *conversation_id)),
                    _ => None,
                })
                .expect("Window B StartConversation must carry request_id")
        })
        .unwrap();

    assert_ne!(
        req_a, req_b,
        "concurrent StartConversation requests across windows must have distinct request_ids"
    );

    let mut conv_a = shale_core::Conversation::new("Window A initial prompt");
    conv_a.id = conv_a_id;
    let tree_a = shale_core::ConversationTree::new(conv_a);

    let mut conv_b = shale_core::Conversation::new("Window B initial prompt");
    conv_b.id = conv_b_id;
    let tree_b = shale_core::ConversationTree::new(conv_b);

    let ev_a = CoreEvent::ConversationCreated {
        request_id: Some(req_a),
        tree: Box::new(tree_a),
    };
    let ev_b = CoreEvent::ConversationCreated {
        request_id: Some(req_b),
        tree: Box::new(tree_b),
    };

    let broadcast_sequence = if deliver_b_first {
        vec![ev_b, ev_a]
    } else {
        vec![ev_a, ev_b]
    };

    // Deliver every broadcast event to BOTH windows (mirroring window_bridge.rs).
    for ev in broadcast_sequence {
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

    // Assert exact destination conversation ID, content, and attachments for Window A.
    let sends_a: Vec<_> = cmds_a
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::StartConversation {
                conversation_id,
                content,
                attachments,
                ..
            } => Some((*conversation_id, content.clone(), attachments.clone())),
            AppCommand::SendMessage { .. } => panic!("the message must be sent only once"),
            _ => None,
        })
        .collect();
    assert_eq!(
        sends_a.len(),
        1,
        "Window A must send its message exactly once"
    );
    assert_eq!(sends_a[0].0, conv_a_id);
    assert_eq!(sends_a[0].1, "Window A initial prompt");
    assert_eq!(sends_a[0].2, vec![att_a1, att_a2]);

    // Assert exact destination conversation ID, content, and attachments for Window B.
    let sends_b: Vec<_> = cmds_b
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::StartConversation {
                conversation_id,
                content,
                attachments,
                ..
            } => Some((*conversation_id, content.clone(), attachments.clone())),
            AppCommand::SendMessage { .. } => panic!("the message must be sent only once"),
            _ => None,
        })
        .collect();
    assert_eq!(
        sends_b.len(),
        1,
        "Window B must send its message exactly once"
    );
    assert_eq!(sends_b[0].0, conv_b_id);
    assert_eq!(sends_b[0].1, "Window B initial prompt");
    assert_eq!(sends_b[0].2, vec![att_b]);

    cx.update_window(handle_a.into(), |_, _, cx| {
        assert_eq!(
            view_a.read(cx).state().active_conversation_id(),
            Some(conv_a_id)
        );
        assert!(view_a.read(cx).state().pending_sends.is_empty());
    })
    .unwrap();
    cx.update_window(handle_b.into(), |_, _, cx| {
        assert_eq!(
            view_b.read(cx).state().active_conversation_id(),
            Some(conv_b_id)
        );
        assert!(view_b.read(cx).state().pending_sends.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn multi_window_concurrent_first_message_creates_route_accurately_in_both_arrival_orders(
    cx: &mut TestAppContext,
) {
    run_concurrent_two_window_create_order_case(cx, false);
    run_concurrent_two_window_create_order_case(cx, true);
}

#[gpui_kit::test]
fn failed_create_restores_composer_draft_and_subsequent_unrelated_load_or_create_never_sends(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.accept_initial_conversation = false;
    let (handle, view, commands) = mount_window(cx, state);

    let att_text = make_test_attachment(
        shale_core::AttachmentKind::File,
        "incident.log",
        "text/plain",
        "ERROR: disk full",
    );
    let att_image = make_test_attachment(
        shale_core::AttachmentKind::Image,
        "capture.png",
        "image/png",
        "png-bytes",
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| {
            s.set_value("Investigate failed persistence draft", window, cx);
        });
        view.update(cx, |v, cx| {
            v.state_mut().composer_attachments = vec![att_text.clone(), att_image.clone()];
            cx.notify();
        });
        window.render_frame(cx);

        // Submit first message from blank window.
        window.click("composer-send-btn", cx);
        window.render_frame(cx);

        assert!(composer.read(cx).value().is_empty());
        assert!(view.read(cx).state().composer_attachments.is_empty());
        assert!(!view.read(cx).state().pending_sends.is_empty());

        let create_req_id = commands
            .lock()
            .unwrap()
            .iter()
            .find_map(|c| match c {
                AppCommand::StartConversation { request_id, .. } => *request_id,
                _ => None,
            })
            .expect("StartConversation must include request_id");

        // Engine reports creation failure for this request.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationCreateFailed {
                    request_id: Some(create_req_id),
                    error: "Could not create conversation: SQLite I/O error".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Draft text and attachments must be cleanly restored and pending state cleared.
        assert_eq!(
            composer.read(cx).value().as_ref(),
            "Investigate failed persistence draft"
        );
        assert_eq!(
            view.read(cx).state().composer_attachments,
            vec![att_text.clone(), att_image.clone()]
        );
        assert!(view.read(cx).state().pending_sends.is_empty());
        assert!(view.read(cx).state().pending_create_request_id.is_none());
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|n| n.title == "Create Failed")
        );

        // Now deliver an unrelated existing conversation load (both unrequested broadcast and
        // explicit selection) plus an unrelated window's ConversationCreated.
        let existing_conv = shale_core::Conversation::new("Unrelated Existing Chat");
        let existing_id = existing_conv.id;
        let existing_msg = shale_core::Message::user(existing_id, None, "existing prompt");
        let existing_tree =
            shale_core::ConversationTree::from_messages(existing_conv, vec![existing_msg])
                .expect("existing tree");

        let other_window_tree =
            shale_core::ConversationTree::new(shale_core::Conversation::new("Other Window Thread"));

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(existing_tree.clone()),
                },
                window,
                cx,
            );
            v.state_mut().pending_conversation_id = Some(existing_id);
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(existing_tree),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::ConversationCreated {
                    request_id: Some(create_req_id.saturating_add(999)),
                    tree: Box::new(other_window_tree),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let cmds = commands.lock().unwrap();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, AppCommand::SendMessage { .. })),
            "unrelated ConversationLoaded / ConversationCreated after a failed create must emit zero SendMessage commands"
        );
        // The user picked another chat, so the draft waits for the next one without a chat.
        assert!(composer.read(cx).value().is_empty());
        assert!(view.read(cx).state().composer_attachments.is_empty());
        let stored = cmds.iter().rev().find_map(|c| match c {
            AppCommand::SaveComposerDraft {
                conversation_id: None,
                text,
                attachments,
                closing: true,
                ..
            } => Some((text.as_str(), attachments.clone())),
            _ => None,
        });
        assert_eq!(
            stored,
            Some((
                "Investigate failed persistence draft",
                Some(vec![att_text, att_image])
            ))
        );
    })
    .unwrap();
}

/// Mounts a blank window scoped the way the desktop app scopes its windows.
fn mount_blank_scoped_window(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    mount_window(cx, state)
}

fn apply_event(
    view: &Entity<ShaleRootView>,
    event: CoreEvent,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    view.update(cx, |v, cx| v.apply_core_event(event, window, cx));
    window.render_frame(cx);
}

fn type_in_composer(
    view: &Entity<ShaleRootView>,
    text: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    let composer = view.read(cx).composer_input().clone();
    composer.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
    window.render_frame(cx);
}

fn composer_text(view: &Entity<ShaleRootView>, cx: &gpui_kit::App) -> String {
    view.read(cx).composer_input().read(cx).value().to_string()
}

/// Sends `text` from the composer and returns the request ID of the create it triggered.
fn submit_first_message(
    view: &Entity<ShaleRootView>,
    commands: &Arc<Mutex<Vec<AppCommand>>>,
    text: &str,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) -> u64 {
    type_in_composer(view, text, window, cx);
    window.click("composer-send-btn", cx);
    window.render_frame(cx);
    last_create_request_id(commands)
}

fn last_create_request_id(commands: &Arc<Mutex<Vec<AppCommand>>>) -> u64 {
    commands
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|c| match c {
            AppCommand::CreateConversation { request_id, .. }
            | AppCommand::StartConversation { request_id, .. } => *request_id,
            _ => None,
        })
        .expect("a create must carry a request_id")
}

/// Destination, text, and attachments of every message sent so far.
fn sent_messages(
    commands: &Arc<Mutex<Vec<AppCommand>>>,
) -> Vec<(
    shale_core::ConversationId,
    String,
    Vec<shale_core::Attachment>,
)> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage {
                conversation_id,
                content,
                attachments,
                ..
            }
            | AppCommand::StartConversation {
                conversation_id,
                content,
                attachments,
                ..
            } => Some((*conversation_id, content.clone(), attachments.clone())),
            _ => None,
        })
        .collect()
}

fn create_failed(request_id: u64) -> CoreEvent {
    CoreEvent::ConversationCreateFailed {
        request_id: Some(request_id),
        error: "Could not create conversation: disk full".into(),
    }
}

/// Builds the success event for `request_id` along with the new conversation's ID, which the
/// window has chosen if it asked for the chat with a first message.
fn create_succeeded(
    commands: &Arc<Mutex<Vec<AppCommand>>>,
    request_id: u64,
) -> (shale_core::ConversationId, CoreEvent) {
    let mut conversation = Conversation::new("Created Chat");
    let started = commands.lock().unwrap().iter().find_map(|c| match c {
        AppCommand::StartConversation {
            request_id: Some(started),
            conversation_id,
            ..
        } if *started == request_id => Some(*conversation_id),
        _ => None,
    });
    if let Some(id) = started {
        conversation.id = id;
    }
    let conversation_id = conversation.id;
    let event = CoreEvent::ConversationCreated {
        request_id: Some(request_id),
        tree: Box::new(ConversationTree::new(conversation)),
    };
    (conversation_id, event)
}

/// Opens an existing chat by clicking it in the sidebar, then delivers its load.
fn open_existing_chat(
    view: &Entity<ShaleRootView>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) -> shale_core::ConversationId {
    let conversation = Conversation::new("Chat X");
    let conversation_id = conversation.id;
    apply_event(
        view,
        CoreEvent::ConversationsLoaded {
            conversations: vec![shale_core::ConversationSummary {
                id: conversation_id,
                title: conversation.title.clone(),
                folder_id: None,
                pinned: false,
                archived: false,
                tags: Vec::new(),
                preset_id: None,
                created_at: conversation.created_at,
                updated_at: conversation.updated_at,
                message_count: 0,
                preview: None,
            }],
            folders: Vec::new(),
        },
        window,
        cx,
    );
    window.click("sidebar-thread-0", cx);
    apply_event(
        view,
        CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(conversation)),
        },
        window,
        cx,
    );
    assert_eq!(
        view.read(cx).state().active_conversation_id(),
        Some(conversation_id)
    );
    conversation_id
}

#[gpui_kit::test]
fn failed_create_after_opening_another_chat_keeps_the_draft_out_of_that_chat(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_blank_scoped_window(cx);
    let attachment = make_test_attachment(
        shale_core::AttachmentKind::File,
        "old.log",
        "text/plain",
        "old context",
    );

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, _| {
            v.state_mut().composer_attachments = vec![attachment.clone()];
        });
        let old_request = submit_first_message(&view, &commands, "OLD PROMPT", window, cx);

        let chat_x = open_existing_chat(&view, window, cx);
        type_in_composer(&view, "REPLY FOR X", window, cx);
        apply_event(&view, create_failed(old_request), window, cx);
        commands.lock().unwrap().clear();

        // The reply is untouched, and the failed message is offered separately.
        assert_eq!(composer_text(&view, cx), "REPLY FOR X");
        assert!(view.read(cx).state().composer_attachments.is_empty());
        assert_eq!(
            window.find("failed-send-text-0").label(),
            Some("OLD PROMPT")
        );

        // Restoring never overwrites a draft in progress.
        window.click("failed-send-restore-0", cx);
        window.render_frame(cx);
        assert_eq!(composer_text(&view, cx), "REPLY FOR X");
        assert!(window.try_find("failed-send-0").is_some());

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        assert_eq!(
            sent_messages(&commands),
            vec![(chat_x, "REPLY FOR X".to_owned(), Vec::new())]
        );

        // With the composer free, Restore brings text and attachment back in a blank chat, so
        // sending again creates a new conversation instead of posting into chat X.
        window.click("failed-send-restore-0", cx);
        window.render_frame(cx);
        assert_eq!(composer_text(&view, cx), "OLD PROMPT");
        assert_eq!(
            view.read(cx).state().composer_attachments,
            vec![attachment.clone()]
        );
        assert!(view.read(cx).state().active_tree.is_none());
        assert!(window.try_find("failed-send-0").is_none());

        window.click("composer-send-btn", cx);
        window.render_frame(cx);
        let retry_request = last_create_request_id(&commands);
        assert_ne!(retry_request, old_request);
        let (_, text, attachments) = sent_messages(&commands).pop().expect("sent again");
        assert_eq!(
            (text.as_str(), attachments),
            ("OLD PROMPT", vec![attachment])
        );
        let sent = sent_messages(&commands).len();
        let (_, created) = create_succeeded(&commands, retry_request);
        apply_event(&view, created, window, cx);
        assert_eq!(sent_messages(&commands).len(), sent, "sent only once");
    })
    .unwrap();
}

#[gpui_kit::test]
fn failed_create_does_not_merge_into_text_typed_on_the_blank_chat(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_blank_scoped_window(cx);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let request = submit_first_message(&view, &commands, "FIRST", window, cx);
        type_in_composer(&view, "NEXT THOUGHT", window, cx);
        apply_event(&view, create_failed(request), window, cx);

        assert_eq!(composer_text(&view, cx), "NEXT THOUGHT");
        assert!(window.try_find("failed-send-0").is_some());

        window.click("failed-send-discard-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("failed-send-0").is_none());
        assert_eq!(composer_text(&view, cx), "NEXT THOUGHT");
    })
    .unwrap();
}

type SentTarget = (String, Option<shale_core::ProviderId>, ProviderKind, String);

/// Text, provider and model of every message sent so far.
fn sent_targets(commands: &Arc<Mutex<Vec<AppCommand>>>) -> Vec<SentTarget> {
    commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            AppCommand::SendMessage {
                content,
                provider_id,
                provider,
                model_id,
                ..
            }
            | AppCommand::StartConversation {
                content,
                provider_id,
                provider,
                model_id,
                ..
            } => Some((content.clone(), *provider_id, *provider, model_id.clone())),
            _ => None,
        })
        .collect()
}

/// The window, its view, the commands it sent, and the hosted and local provider IDs.
type TwoProviderWindow = (
    WindowHandle<Root>,
    Entity<ShaleRootView>,
    Arc<Mutex<Vec<AppCommand>>>,
    shale_core::ProviderId,
    shale_core::ProviderId,
);

/// Lets the chat continue with a model of the custom endpoint.
fn use_custom_model(state: &mut shale_ui::ShaleUiState, model_id: &str) {
    mark_everything_loaded(state);
    let card = state
        .providers
        .iter()
        .find(|card| card.kind == ProviderKind::OpenAiCompatible)
        .map(|card| card.id);
    assert!(card.is_some());
    state.select_model_with_provider(card, ProviderKind::OpenAiCompatible, model_id);
}

/// Mounts a blank window with a ready hosted and local provider, set to `window_kind`. The
/// models are named "hosted-model" and "local-model". Returns the two provider IDs last.
fn mount_window_with_two_providers(
    cx: &mut TestAppContext,
    window_kind: ProviderKind,
) -> TwoProviderWindow {
    let hosted = shale_core::ProviderConfig::for_kind(ProviderKind::OpenAi);
    let local = shale_core::ProviderConfig::for_kind(ProviderKind::Ollama);
    let (hosted_id, local_id) = (hosted.id, local.id);
    let mut state = shale_ui::ShaleUiState::default();
    state.multi_window_scoped = true;
    state.configured_keys = vec![ProviderKind::OpenAi];
    state.configured_provider_ids = vec![hosted_id];
    state.providers = vec![hosted, local];
    mark_everything_loaded(&mut state);
    if window_kind.is_local() {
        state.select_model_with_provider(Some(local_id), ProviderKind::Ollama, "local-model");
    } else {
        state.select_model_with_provider(Some(hosted_id), ProviderKind::OpenAi, "hosted-model");
    }
    let (handle, view, commands) = mount_window(cx, state);
    (handle, view, commands, hosted_id, local_id)
}

/// Opens `prompt` from Quick Ask in a full chat with the given model, and fails the create.
fn fail_quick_ask_promotion(
    view: &Entity<ShaleRootView>,
    commands: &Arc<Mutex<Vec<AppCommand>>>,
    prompt: &str,
    (provider_id, provider, model_id): (shale_core::ProviderId, ProviderKind, &str),
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    window.click("titlebar-quick-ask", cx);
    let input = view.read(cx).quick_ask_input().clone();
    input.update(cx, |s, cx| s.set_value(prompt.to_owned(), window, cx));
    view.update(cx, |v, _| {
        v.state_mut()
            .select_quick_ask_model(Some(provider_id), provider, model_id);
    });
    window.render_frame(cx);
    window.click("quick-ask-promote", cx);
    window.render_frame(cx);
    let request_id = last_create_request_id(commands);
    apply_event(view, create_failed(request_id), window, cx);
    // The failed attempt is not part of what the tests look at.
    commands.lock().unwrap().clear();
}

/// Sends the composer's draft from a blank chat and lets its create succeed.
fn send_draft_in_new_chat(
    view: &Entity<ShaleRootView>,
    commands: &Arc<Mutex<Vec<AppCommand>>>,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::App,
) {
    window.click("composer-send-btn", cx);
    window.render_frame(cx);
    let (_, created) = create_succeeded(commands, last_create_request_id(commands));
    apply_event(view, created, window, cx);
}

#[gpui_kit::test]
fn restored_hosted_message_leaves_later_messages_on_the_local_model(cx: &mut TestAppContext) {
    // From a blank chat the draft returns by itself; from an open chat it needs Restore.
    for from_open_chat in [false, true] {
        let (handle, view, commands, hosted_id, local_id) =
            mount_window_with_two_providers(cx, ProviderKind::Ollama);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            if from_open_chat {
                open_existing_chat(&view, window, cx);
            }
            let hosted = (hosted_id, ProviderKind::OpenAi, "hosted-model");
            fail_quick_ask_promotion(&view, &commands, "HARMLESS", hosted, window, cx);
            if from_open_chat {
                window.click("failed-send-restore-0", cx);
                window.render_frame(cx);
            }
            assert_eq!(composer_text(&view, cx), "HARMLESS");
            let notice = window.find("composer-draft-model");
            let notice = notice.label().expect("the model is announced");
            assert!(notice.starts_with("Only this message goes to"), "{notice}");
            assert_eq!(view.read(cx).state().active_model_id, "local-model");

            send_draft_in_new_chat(&view, &commands, window, cx);
            assert!(window.try_find("composer-draft-model").is_none());
            open_existing_chat(&view, window, cx);
            type_in_composer(&view, "PRIVATE", window, cx);
            window.click("composer-send-btn", cx);

            assert_eq!(
                sent_targets(&commands),
                vec![
                    (
                        "HARMLESS".to_owned(),
                        Some(hosted_id),
                        ProviderKind::OpenAi,
                        "hosted-model".to_owned()
                    ),
                    (
                        "PRIVATE".to_owned(),
                        Some(local_id),
                        ProviderKind::Ollama,
                        "local-model".to_owned()
                    ),
                ],
                "from_open_chat = {from_open_chat}"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn loading_preferences_does_not_move_a_restored_local_message_to_a_hosted_model(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands, _, local_id) =
        mount_window_with_two_providers(cx, ProviderKind::OpenAi);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let local = (local_id, ProviderKind::Ollama, "local-model");
        fail_quick_ask_promotion(&view, &commands, "PRIVATE", local, window, cx);
        assert_eq!(composer_text(&view, cx), "PRIVATE");

        // Opening another window makes the engine send the saved settings to every window.
        let preferences = view.read(cx).state().to_preferences();
        assert_eq!(preferences.active_provider, ProviderKind::OpenAi);
        apply_event(
            &view,
            CoreEvent::PreferencesLoaded { preferences },
            window,
            cx,
        );
        assert!(window.try_find("composer-draft-model").is_some());

        send_draft_in_new_chat(&view, &commands, window, cx);
        assert_eq!(
            sent_targets(&commands),
            vec![(
                "PRIVATE".to_owned(),
                Some(local_id),
                ProviderKind::Ollama,
                "local-model".to_owned()
            )]
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn restored_hosted_message_stays_local_under_the_local_private_preset(cx: &mut TestAppContext) {
    let (handle, view, commands, hosted_id, local_id) =
        mount_window_with_two_providers(cx, ProviderKind::Ollama);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let preset = shale_core::builtin_presets()
            .into_iter()
            .find(|p| p.name == "Local Private")
            .expect("built-in preset");
        let preset_id = preset.id;
        let hosted = (hosted_id, ProviderKind::OpenAi, "hosted-model");
        fail_quick_ask_promotion(&view, &commands, "QUESTION", hosted, window, cx);
        // The preset arrives as the choice of this window while the restored draft waits.
        view.update(cx, |v, _| v.state_mut().multi_window_scoped = false);
        let preset_model = preset.default_model.clone().expect("model");
        let preferences = shale_core::AppPreferences {
            active_provider: ProviderKind::Ollama,
            active_provider_id: Some(local_id),
            active_provider_id_is_exact: true,
            active_model_id: preset_model.clone(),
            model_params: ModelParams {
                local_only: true,
                ..preset.default_params.clone()
            },
            ..view.read(cx).state().to_preferences()
        };
        apply_event(
            &view,
            CoreEvent::PreferencesLoaded { preferences },
            window,
            cx,
        );
        apply_event(
            &view,
            CoreEvent::PresetsUpdated {
                presets: vec![preset],
                active_preset_id: Some(preset_id),
            },
            window,
            cx,
        );
        let notice = window.find("composer-draft-model");
        let notice = notice.label().expect("the kept model is announced");
        assert!(
            notice.starts_with("Local Private is on, so this message goes to"),
            "{notice}"
        );

        send_draft_in_new_chat(&view, &commands, window, cx);
        let sent = sent_targets(&commands);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].2, ProviderKind::Ollama);
        assert_eq!(sent[0].3, preset_model);
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_of_a_restored_message_ends_with_that_draft_or_a_new_choice(cx: &mut TestAppContext) {
    for clear_draft in [true, false] {
        let (handle, view, commands, hosted_id, local_id) =
            mount_window_with_two_providers(cx, ProviderKind::Ollama);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let hosted = (hosted_id, ProviderKind::OpenAi, "hosted-model");
            fail_quick_ask_promotion(&view, &commands, "HARMLESS", hosted, window, cx);
            if clear_draft {
                type_in_composer(&view, "", window, cx);
            } else {
                view.update(cx, |v, _| {
                    v.state_mut().select_model_with_provider(
                        Some(local_id),
                        ProviderKind::Ollama,
                        "local-model",
                    );
                });
            }
            type_in_composer(&view, "PRIVATE", window, cx);
            assert!(window.try_find("composer-draft-model").is_none());

            send_draft_in_new_chat(&view, &commands, window, cx);
            let sent = sent_targets(&commands);
            assert_eq!(sent.len(), 1);
            assert_eq!(
                sent[0].2,
                ProviderKind::Ollama,
                "clear_draft = {clear_draft}"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn mod_enter_during_an_edit_sends_the_edit_and_keeps_the_draft(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_blank_scoped_window(cx);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let chat = open_existing_chat(&view, window, cx);
        view.update(cx, |v, _| {
            let state = v.state_mut();
            let tree = state.active_tree.as_mut().expect("chat is open");
            let message_id = tree
                .insert_message(Message::user(chat, None, "SENT"))
                .unwrap();
            let _ = state.begin_message_edit(message_id, "UNSENT DRAFT");
        });
        type_in_composer(&view, "EDITED", window, cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |s, cx| s.focus(window, cx));
        window.render_frame(cx);
        commands.lock().unwrap().clear();
        window.press(&mod_shortcut("enter"), cx);
    })
    .unwrap();
    // The input's own Enter event is delivered only after the window update above.
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, _, cx| {
        assert_eq!(composer_text(&view, cx), "UNSENT DRAFT");
    })
    .unwrap();
    assert!(sent_messages(&commands).is_empty());
    let commands = commands.lock().unwrap();
    let edits: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            AppCommand::EditAndBranch { new_content, .. } => Some(new_content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(edits, ["EDITED"]);
}

#[gpui_kit::test]
fn failed_create_restore_keeps_the_draft_set_aside_by_an_edit(cx: &mut TestAppContext) {
    let (handle, view, commands) = mount_blank_scoped_window(cx);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let request = submit_first_message(&view, &commands, "FIRST", window, cx);
        let chat = open_existing_chat(&view, window, cx);
        apply_event(&view, create_failed(request), window, cx);

        // Edit a message while a draft is unsent, then clear the edit text.
        view.update(cx, |v, _| {
            let state = v.state_mut();
            let tree = state.active_tree.as_mut().expect("chat is open");
            let message_id = tree
                .insert_message(Message::user(chat, None, "SENT"))
                .unwrap();
            let _ = state.begin_message_edit(message_id, "UNSENT DRAFT");
        });
        window.render_frame(cx);
        assert_eq!(composer_text(&view, cx), "");

        window.click("failed-send-restore-0", cx);
        window.render_frame(cx);
        assert!(window.try_find("failed-send-0").is_some());
        let draft = view.update(cx, |v, _| v.state_mut().end_message_edit());
        assert_eq!(draft.as_deref(), Some("UNSENT DRAFT"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn second_submit_before_first_create_resolves_keeps_both_messages(cx: &mut TestAppContext) {
    for first_create_fails in [true, false] {
        let (handle, view, commands) = mount_blank_scoped_window(cx);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let first_request = submit_first_message(&view, &commands, "FIRST", window, cx);
            let second_request = submit_first_message(&view, &commands, "SECOND", window, cx);
            assert_ne!(first_request, second_request);

            let sent = sent_messages(&commands);
            if first_create_fails {
                apply_event(&view, create_failed(first_request), window, cx);
                // The window is about to switch to SECOND's chat, so FIRST stays out of the composer.
                assert_eq!(composer_text(&view, cx), "");
                assert_eq!(window.find("failed-send-text-0").label(), Some("FIRST"));
                assert!(
                    view.read(cx)
                        .state()
                        .notifications
                        .iter()
                        .any(|n| n.title == "Create Failed")
                );
            } else {
                let (first_chat, created) = create_succeeded(&commands, first_request);
                apply_event(&view, created, window, cx);
                assert!(
                    view.read(cx).state().active_tree.is_none(),
                    "a superseded create must not switch the window"
                );
                assert_eq!(first_chat, sent[0].0);
            }

            let (second_chat, created) = create_succeeded(&commands, second_request);
            apply_event(&view, created, window, cx);
            assert_eq!(second_chat, sent[1].0);
            assert_eq!(
                (sent[0].1.as_str(), sent[1].1.as_str()),
                ("FIRST", "SECOND")
            );
            assert_eq!(sent_messages(&commands), sent, "each is sent only once");
            assert_eq!(
                view.read(cx).state().active_conversation_id(),
                Some(second_chat)
            );
            assert_eq!(
                view.read(cx).state().failed_sends.len(),
                usize::from(first_create_fails)
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn new_chat_before_first_create_resolves_keeps_the_queued_message(cx: &mut TestAppContext) {
    for first_create_fails in [true, false] {
        let (handle, view, commands) = mount_blank_scoped_window(cx);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            let first_request = submit_first_message(&view, &commands, "FIRST", window, cx);
            window.click("sidebar-new-chat", cx);
            window.render_frame(cx);
            let new_chat_request = last_create_request_id(&commands);
            assert_ne!(first_request, new_chat_request);

            if first_create_fails {
                apply_event(&view, create_failed(first_request), window, cx);
                assert!(window.try_find("failed-send-0").is_some());
                assert_eq!(sent_messages(&commands).len(), 1, "not sent again");
            } else {
                let (first_chat, created) = create_succeeded(&commands, first_request);
                apply_event(&view, created, window, cx);
                assert_eq!(
                    sent_messages(&commands),
                    vec![(first_chat, "FIRST".to_owned(), Vec::new())]
                );
            }

            let (new_chat, created) = create_succeeded(&commands, new_chat_request);
            apply_event(&view, created, window, cx);
            assert_eq!(
                view.read(cx).state().active_conversation_id(),
                Some(new_chat)
            );
            assert_eq!(composer_text(&view, cx), "");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn create_finishing_after_opening_another_chat_sends_without_switching_windows(
    cx: &mut TestAppContext,
) {
    let (handle, view, commands) = mount_blank_scoped_window(cx);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let request = submit_first_message(&view, &commands, "FIRST", window, cx);
        let chat_x = open_existing_chat(&view, window, cx);
        type_in_composer(&view, "REPLY FOR X", window, cx);

        let (first_chat, created) = create_succeeded(&commands, request);
        apply_event(&view, created, window, cx);
        assert_eq!(
            view.read(cx).state().active_conversation_id(),
            Some(chat_x),
            "the reply being typed for chat X must stay with chat X"
        );
        window.click("composer-send-btn", cx);
        assert_eq!(
            sent_messages(&commands),
            vec![
                (first_chat, "FIRST".to_owned(), Vec::new()),
                (chat_x, "REPLY FOR X".to_owned(), Vec::new()),
            ]
        );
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
                score: 0.94,
                ..Default::default()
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
                            ..Default::default()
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
fn conversation_switch_clears_view_preview_caches_and_resets_scroller(cx: &mut TestAppContext) {
    use shale_core::{ToolApprovalState, ToolCallOutput, ToolCallRecord};

    let conv_a = Conversation::new("Chat A with Tools");
    let cid_a = conv_a.id;
    let mut tree_a = ConversationTree::new(conv_a);
    let u_a = Message::user(cid_a, None, "Inspect logs");
    let u_a_id = u_a.id;
    tree_a.insert_message(u_a).unwrap();

    let mut tc_done = ToolCallRecord::pending(
        "local-fs",
        "read_log",
        serde_json::json!({"path": "/var/log/app.log"}),
    );
    let tc_done_id = tc_done.id;
    tc_done.approval = ToolApprovalState::Approved;
    tc_done.output = Some(ToolCallOutput {
        content: "log line\n".repeat(400),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    let tc_pending = ToolCallRecord::pending(
        "local-fs",
        "write_patch",
        serde_json::json!({"diff": "a".repeat(2048)}),
    );
    let mut a_a = Message::assistant(
        cid_a,
        Some(u_a_id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Running tool calls",
        MessageStatus::Streaming,
    );
    a_a.tool_calls = vec![tc_done, tc_pending];
    tree_a.insert_message(a_a).unwrap();

    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree_a);
    state.expanded_tool_outputs.insert(tc_done_id);

    let (handle, view, _) = mount_window(cx, state);

    // Render Chat A so both tool_output_preview_cache and approval_preview_cache populate.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let root = view.read(cx);
        assert!(
            root.cached_tool_output_preview_count() > 0,
            "expanded tool output on Chat A must populate tool_output_preview_cache"
        );
        assert!(
            root.cached_approval_preview_count() > 0,
            "pending approval card on Chat A must populate approval_preview_cache"
        );
        assert_eq!(root.scroller().read(cx).item_count(), 2);
    })
    .unwrap();

    // Switch to Chat B (1 message) and verify per-conversation preview caches are cleared
    // and MessageScroller resets cleanly to the new thread length.
    let conv_b = Conversation::new("Chat B Clean");
    let cid_b = conv_b.id;
    let mut tree_b = ConversationTree::new(conv_b);
    tree_b
        .insert_message(Message::user(cid_b, None, "Fresh thread"))
        .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationLoaded {
                    tree: Box::new(tree_b),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let root = view.read(cx);
        assert_eq!(
            root.cached_tool_output_preview_count(),
            0,
            "switching chats must clear tool_output_preview_cache"
        );
        assert_eq!(
            root.cached_approval_preview_count(),
            0,
            "switching chats must clear approval_preview_cache"
        );
        assert!(root.state().expanded_tool_outputs.is_empty());
        assert_eq!(root.scroller().read(cx).item_count(), 1);
    })
    .unwrap();
}

#[gpui_kit::test]
fn message_context_menu_deletes_only_after_confirmation(cx: &mut TestAppContext) {
    let mut state = shale_ui::ShaleUiState::default();
    let mut tree = ConversationTree::new(Conversation::new("Delete message"));
    let conv_id = tree.conversation().id;
    let prompt_id = tree
        .insert_message(Message::user(conv_id, None, "Prompt"))
        .expect("insert prompt");
    let [first, second] = ["First answer", "Second answer"].map(|text| {
        tree.insert_message(Message::assistant(
            conv_id,
            Some(prompt_id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            text,
            MessageStatus::Complete,
        ))
        .expect("insert answer")
    });
    state.active_tree = Some(tree);
    let (handle, view, commands) = mount_window(cx, state);

    let open_confirmation = |row: usize, cx: &mut TestAppContext| {
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.right_click(("msg-row", row), cx);
        })
        .unwrap();
        // The menu is built in a deferred callback, after this update ends.
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            window.within("popup-menu").click(0usize, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };

    // The prompt has replies on two branches; Cancel and Escape leave everything alone.
    open_confirmation(0, cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let banner = window.find("composer-delete-message-banner");
        assert_eq!(
            banner.label(),
            Some(
                "Permanently delete the highlighted message and the 2 messages below it on all branches?"
            )
        );
        window.click("composer-delete-message-cancel", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-delete-message-banner").is_none());
    })
    .unwrap();
    open_confirmation(0, cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-delete-message-banner").is_none());
    })
    .unwrap();
    // Switching branches takes the message in question off the screen, and the question with it.
    open_confirmation(1, cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("composer-delete-message-banner").is_some());
        window.click("branch-prev", cx);
        window.render_frame(cx);
        assert_eq!(window.find("branch-counter").label(), Some("1/2"));
        assert!(window.try_find("composer-delete-message-banner").is_none());
        window.click("branch-next", cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert!(
        !commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, AppCommand::DeleteMessage { .. }))
    );

    // Confirming on the second answer sends exactly one command for it.
    open_confirmation(1, cx);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-delete-message-confirm", cx);
        window.render_frame(cx);
        assert!(window.try_find("composer-delete-message-banner").is_none());
        let deleted: Vec<_> = commands
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| match c {
                AppCommand::DeleteMessage {
                    conversation_id,
                    message_id,
                } => Some((*conversation_id, *message_id)),
                _ => None,
            })
            .collect();
        assert_eq!(deleted, vec![(conv_id, second)]);

        // An ordinary message does not name its parent: it waits behind the deletion in the
        // engine and then replies to the branch that is left.
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("My next question", window, cx);
        });
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert!(matches!(
            commands.lock().unwrap().last(),
            Some(AppCommand::SendMessage { parent_id: None, content, .. })
                if content == "My next question"
        ));

        // The row waits for the engine, then the sibling branch takes its place.
        assert_eq!(window.find("branch-counter").label(), Some("2/2"));
        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::MessageDeleted {
                    conversation_id: conv_id,
                    message_id: second,
                    active_leaf: Some(first),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        let path: Vec<_> = view
            .read(cx)
            .state()
            .active_messages()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(path, vec![prompt_id, first]);
        assert!(window.try_find("branch-counter").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn deleting_the_message_being_edited_holds_the_edit_and_restores_the_draft(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    let mut tree = ConversationTree::new(Conversation::new("Delete while editing"));
    let conv_id = tree.conversation().id;
    let kept = tree
        .insert_message(Message::user(conv_id, None, "Kept prompt"))
        .expect("insert kept prompt");
    let edited = tree
        .insert_message(Message::user(conv_id, Some(kept), "Edited prompt"))
        .expect("insert edited prompt");
    state.active_tree = Some(tree);
    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        composer.update(cx, |input, cx| {
            input.set_value("Unsent draft", window, cx);
        });
        window.hover(("msg-row", 1usize), cx);
        window.click(("msg-edit-branch", 1usize), cx);
        assert_eq!(view.read(cx).state().editing_message_id, Some(edited));
        composer.update(cx, |input, cx| {
            input.set_value("Reworked prompt", window, cx);
        });

        // Submitting while the deletion is unanswered would lose the text with the message. The
        // deletion can come from another window.
        view.update(cx, |view, cx| {
            let pending = CoreEvent::MessageDeletePending {
                conversation_id: conv_id,
                message_id: edited,
            };
            view.apply_core_event(pending, window, cx);
        });
        commands.lock().unwrap().clear();
        window.render_frame(cx);
        window.click("composer-send-btn", cx);
        assert!(commands.lock().unwrap().is_empty());
        assert_eq!(view.read(cx).state().editing_message_id, Some(edited));
        assert_eq!(composer.read(cx).value().as_ref(), "Reworked prompt");

        view.update(cx, |view, cx| {
            view.apply_core_event(
                CoreEvent::MessageDeleted {
                    conversation_id: conv_id,
                    message_id: edited,
                    active_leaf: Some(kept),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        // The edit is over, and the draft that it had replaced is back.
        assert_eq!(view.read(cx).state().editing_message_id, None);
        assert_eq!(composer.read(cx).value().as_ref(), "Unsent draft");
    })
    .unwrap();
}

#[gpui_kit::test]
fn an_open_rename_box_does_not_keep_a_title_that_was_replaced(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    let summary = state.conversations[0].clone();
    state.renaming_conversation_id = Some(summary.id);
    let (handle, view, _commands) = mount_window(cx, state);
    cx.update_window(handle.into(), |_, window, cx| {
        let input = view.read(cx).rename_input().clone();
        input.update(cx, |s, cx| s.set_value(summary.title.clone(), window, cx));
        let retitle = |title: &str, window: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
            let mut conversation = Conversation::new(title);
            conversation.id = summary.id;
            view.update(cx, |view, cx| {
                view.state_mut().renaming_conversation_id = Some(summary.id);
                let event = CoreEvent::ConversationUpdated { conversation };
                view.apply_core_event(event, window, cx);
            });
        };
        retitle("Plan a garden", window, cx);
        assert_eq!(input.read(cx).value().as_ref(), "Plan a garden");

        // What the user has typed stays.
        input.update(cx, |s, cx| s.set_value("My title", window, cx));
        retitle("New Chat", window, cx);
        assert_eq!(input.read(cx).value().as_ref(), "My title");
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

#[gpui_kit::test]
fn reply_stopped_by_safety_filter_shows_the_provider_reason(cx: &mut TestAppContext) {
    // One reply blocked before any text, one cut off part way.
    for content in ["", "Here is how"] {
        let mut state = shale_ui::ShaleUiState::default();
        state.mode = AppMode::Chat;
        let conv = Conversation::new("Safety Stop Test");
        let conv_id = conv.id;
        let user = Message::user(conv_id, None, "Tell me");
        let asst = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::Google,
            "gemini-2.5-pro",
            content,
            MessageStatus::Streaming,
        );
        let asst_id = asst.id;
        state.active_tree =
            Some(ConversationTree::from_messages(conv, vec![user, asst]).expect("valid tree"));
        let (handle, view, _) = mount_window(cx, state);

        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("msg-ended-early-1").is_none());
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamFinished {
                        conversation_id: conv_id,
                        message_id: asst_id,
                        usage: None,
                        latency: None,
                        pricing: None,
                        status: MessageStatus::EndedEarly(StopReason::ContentFilter {
                            provider_reason: "SAFETY".into(),
                        }),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(
                window.find("msg-ended-early-1").label(),
                Some("Stopped by the provider's safety filter (SAFETY)")
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn long_message_error_wraps_inside_its_banner(cx: &mut TestAppContext) {
    let conv = Conversation::new("Slow server");
    let conv_id = conv.id;
    let mut tree = ConversationTree::new(conv);
    let user = tree
        .insert_message(Message::user(conv_id, None, "ping"))
        .unwrap();
    let error = "network error: OpenAI-compatible: no response headers within 300s. If the \
                 server needs longer, raise \"Wait for a model server to respond\" in \
                 Settings \u{2192} General.";
    tree.insert_message(Message::assistant(
        conv_id,
        Some(user),
        ProviderKind::OpenAiCompatible,
        "local-model",
        "",
        MessageStatus::Error(error.into()),
    ))
    .unwrap();
    let mut state = shale_ui::ShaleUiState::default();
    state.active_tree = Some(tree);

    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let handle = cx.open_window(size(px(1024.), px(700.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, Arc::new(|_| {}), window, cx));
        Root::new(view, window, cx)
    });
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let banner = window.find(("message-error", 1usize)).bounds();
        let text = window.find(("message-error-text", 1usize)).bounds();
        assert!(
            text.right() <= banner.right(),
            "error text runs past its banner (text={text:?}, banner={banner:?})"
        );
        assert!(
            text.size.height > px(12.5 * 2.),
            "a long error should take more than one line: {text:?}"
        );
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
                    pricing: None,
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
            &["flowchart · TD", "2 nodes · 1 edge · unterminated"],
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
            assert_eq!(
                math_card_text(window, card_id).as_deref(),
                Some(streaming_label)
            );

            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        usage: None,
                        latency: None,
                        pricing: None,
                        status: MessageStatus::Cancelled,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let label = math_card_text(window, card_id).expect("card label");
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
                        pricing: None,
                        status: MessageStatus::Complete,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            let shown = window.find(id);
            assert_eq!(
                math_card_text(window, id).as_deref(),
                Some(expected.as_str()),
                "{content:?}"
            );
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

#[gpui_kit::test]
fn copy_plain_converts_a_long_reply_in_the_background(cx: &mut TestAppContext) {
    let long = "**word** ".repeat(1_000);
    for (content, expected, waits) in [
        (
            "[^1]: - **Smith**".to_owned(),
            "[^1]: Smith".to_owned(),
            false,
        ),
        (long, "word ".repeat(1_000).trim().to_owned(), true),
    ] {
        let mut tree = ConversationTree::new(Conversation::new("Copy"));
        let conv_id = tree.conversation().id;
        let user = tree
            .insert_message(Message::user(conv_id, None, "write"))
            .expect("user message");
        let reply = tree
            .insert_message(Message::assistant(
                conv_id,
                Some(user),
                ProviderKind::Anthropic,
                "claude-sonnet-4-6",
                content,
                MessageStatus::Complete,
            ))
            .expect("reply");
        let mut state = shale_ui::ShaleUiState::default();
        state.active_tree = Some(tree);
        let (handle, view, _captured) = mount_window(cx, state);
        cx.update_window(handle.into(), |_, window, cx| {
            let scroller = view.read(cx).scroller().clone();
            scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            window.render_frame(cx);
            window.click(("msg-copy-plain", 1usize), cx);
            let copied = view.read(cx).state().copied_plain_message_id;
            assert_eq!(copied, (!waits).then_some(reply));
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, _, cx| {
            assert_eq!(
                view.read(cx).state().copied_plain_message_id,
                Some(reply),
                "the button says so once the text is on the clipboard"
            );
        })
        .unwrap();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected)
        );
    }
}

#[gpui_kit::test]
fn unsaved_reply_is_marked_until_saved_and_failed_turn_shows_its_usage_703_710(
    cx: &mut TestAppContext,
) {
    let mut state = shale_ui::ShaleUiState::default();
    state.mode = AppMode::Chat;
    let conv = Conversation::new("Unsaved Reply");
    let conversation_id = conv.id;
    let user = Message::user(conversation_id, None, "Question");
    let reply = Message::assistant(
        conversation_id,
        Some(user.id),
        ProviderKind::OpenAiCompatible,
        "gpt-4o",
        "Kept **answer**",
        MessageStatus::Streaming,
    );
    let message_id = reply.id;
    state.active_tree =
        Some(ConversationTree::from_messages(conv, vec![user, reply]).expect("valid tree"));
    let (handle, view, _cmds) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        let usage = TokenUsage {
            input_tokens: 300,
            output_tokens: 30,
            ..TokenUsage::default()
        };
        let save_state = |saved| CoreEvent::ReplySaveStateChanged {
            conversation_id,
            message_id,
            saved,
        };
        view.update(cx, |v, cx| {
            let failed = CoreEvent::StreamError {
                conversation_id,
                message_id,
                error: "overloaded".into(),
                usage: Some(usage),
                error_kind: None,
            };
            v.apply_core_event(failed, window, cx);
            v.apply_core_event(save_state(false), window, cx);
        });
        window.render_frame(cx);
        let (session_usage, _) = view.read(cx).state().active_path_usage_and_cost();
        assert_eq!(session_usage, usage);

        let label = window
            .find(("msg-unsaved", 1_usize))
            .label()
            .expect("banner label")
            .to_owned();
        assert!(label.starts_with("Not saved."), "{label}");
        window.click(("msg-unsaved-copy", 1_usize), cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("Kept **answer**".to_owned())
        );

        view.update(cx, |v, cx| v.apply_core_event(save_state(true), window, cx));
        window.render_frame(cx);
        assert!(window.try_find(("msg-unsaved", 1_usize)).is_none());
    })
    .unwrap();
}
