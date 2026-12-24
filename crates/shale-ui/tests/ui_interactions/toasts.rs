use super::helpers::*;
use super::*;

#[gpui_kit::test]
fn toast_notification_stack_displays_core_events_caps_at_three_and_dismisses(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("shale-toast-stack").is_none());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Sync".into(),
                    message: "Indexed 12 threads".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Rate limit".into(),
                    message: "Retrying in 2s".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Success,
                    title: "Key saved".into(),
                    message: "Stored in OS keychain".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title: "Stream failed".into(),
                    message: "Upstream HTTP 503".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Bounded to max 3 visible; oldest ("Sync") evicted
        assert_eq!(view.read(cx).state().notifications.len(), 3);
        assert!(window.try_find("shale-toast-stack").is_some());
        assert!(window.try_find("shale-toast-0").is_some());
        assert!(window.try_find("shale-toast-1").is_some());
        assert!(window.try_find("shale-toast-2").is_some());
        assert!(window.try_find("shale-toast-3").is_none());
        assert_eq!(view.read(cx).state().notifications[1].title, "Key saved");
        assert_eq!(
            view.read(cx).state().notifications[2].title,
            "Stream failed"
        );

        // Dismiss each toast cleanly via its Close button
        window.click("toast-dismiss-0", cx);
        assert_eq!(view.read(cx).state().notifications.len(), 2);
        window.click("toast-dismiss-0", cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        window.click("toast-dismiss-0", cx);
        assert!(view.read(cx).state().notifications.is_empty());
        assert!(window.try_find("shale-toast-stack").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn invalid_zed_theme_json_emits_error_toast_without_corrupting_theme(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-settings", cx);
        window.click("settings-nav-Appearance", cx);
        assert_eq!(view.read(cx).state().settings_tab, SettingsTab::Appearance);

        let prev_bg = cx.theme().background;
        let prev_name = view.read(cx).state().active_theme_name.clone();
        let prev_dark = view.read(cx).state().is_dark;

        // Populate invalid JSON and click Apply
        let zed_input = view.read(cx).zed_theme_input().clone();
        zed_input.update(cx, |s, cx| {
            s.set_value("{ broken zed theme json !!!", window, cx);
        });
        window.render_frame(cx);

        window.click("apply-zed-theme-btn", cx);

        // Active theme must remain completely intact and an Error toast must appear
        assert_eq!(cx.theme().background, prev_bg);
        assert_eq!(view.read(cx).state().active_theme_name, prev_name);
        assert_eq!(view.read(cx).state().is_dark, prev_dark);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .any(|t| t.level == NotificationLevel::Error && t.title == "Invalid Zed theme")
        );
        assert!(window.try_find("shale-toast-stack").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn toast_auto_dismisses_via_gpui_timer_and_coalesces_identical_toasts(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Synced".into(),
                    message: "Catalog ready".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Rate limit".into(),
                    message: "Retrying shortly".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 2);
        assert!(window.try_find("shale-toast-0").is_some());
        assert!(window.try_find("shale-toast-1").is_some());
    })
    .unwrap();

    // Advance virtual clock by 4s -> Info expires, Warning remains.
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_INFO_DURATION_MS,
        ));
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(view.read(cx).state().notifications[0].title, "Rate limit");
        assert!(window.try_find("shale-toast-0").is_some());
        assert!(window.try_find("shale-toast-1").is_none());
    })
    .unwrap();

    // Advance another 4s (8s total) -> Warning expires too.
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_WARNING_DURATION_MS - shale_ui::TOAST_INFO_DURATION_MS,
        ));
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.is_empty());
        assert!(window.try_find("shale-toast-stack").is_none());

        // Push 4 identical errors (simulating a 4-column Arena failure) -> coalesced to 1 toast with ×4 badge.
        view.update(cx, |v, cx| {
            for _ in 0..4 {
                v.apply_core_event(
                    CoreEvent::Notification {
                        level: NotificationLevel::Error,
                        title: "Stream error".into(),
                        message: "Upstream HTTP 503".into(),
                    },
                    window,
                    cx,
                );
            }
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(view.read(cx).state().notifications[0].count, 4);
        assert!(window.try_find("shale-toast-0").is_some());
        assert!(window.try_find("shale-toast-1").is_none());
        let badge = window
            .try_find("shale-toast-count-0")
            .expect("coalesced toast should render count badge");
        assert_eq!(badge.label(), Some("4 occurrences"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_refresh_models_toast_resolves_on_models_updated_and_on_error(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Settings;
    state.settings_tab = shale_ui::SettingsTab::Providers;
    let openai_cfg = state
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::OpenAi)
        .cloned()
        .expect("demo state includes OpenAI provider");

    let (handle, view, commands) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);

        // Click "Models" on the OpenAI provider card.
        window.click("provider-refresh-OpenAI", cx);
        window.render_frame(cx);
        assert!(
            commands.lock().unwrap().iter().any(|cmd| matches!(
                cmd,
                AppCommand::RefreshModels {
                    provider_id: Some(pid),
                    provider: ProviderKind::OpenAi,
                } if *pid == openai_cfg.id
            )),
            "clicking Models must emit AppCommand::RefreshModels"
        );
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(
            view.read(cx).state().notifications[0].title,
            "Refreshing models"
        );

        // ModelsUpdated arrives -> replaces "Refreshing models" in place with "Models refreshed".
        let refreshed_models: Vec<shale_core::ModelInfo> = (0..4)
            .map(|idx| shale_core::ModelInfo {
                id: format!("gpt-test-{idx}"),
                display_name: format!("GPT Test {idx}"),
                provider_kind: ProviderKind::OpenAi,
                context_window: 128_000,
                max_output_tokens: 4_096,
                supports_vision: Some(false),
                supports_tools: true,
                supports_reasoning: false,
                pricing: None,
            })
            .collect();
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ModelsUpdated {
                    provider_id: Some(openai_cfg.id),
                    provider: ProviderKind::OpenAi,
                    models: refreshed_models,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(
            view.read(cx).state().notifications[0].title,
            "Models refreshed"
        );
        assert_eq!(
            view.read(cx).state().notifications[0].level,
            NotificationLevel::Success
        );
        assert!(
            view.read(cx).state().notifications[0]
                .message
                .contains("4 models")
        );

        // Dismiss and click Models again, then simulate a refresh error -> replaces progress toast cleanly.
        window.click("toast-dismiss-0", cx);
        window.click("provider-refresh-OpenAI", cx);
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(
            view.read(cx).state().notifications[0].title,
            "Refreshing models"
        );

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: format!("{} Model Refresh Failed", openai_cfg.display_name),
                    message: "Connection refused".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(
            view.read(cx).state().notifications[0].title,
            format!("{} Model Refresh Failed", openai_cfg.display_name)
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn toast_stack_in_arena_mode_does_not_cover_arena_controls(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.mode = AppMode::Arena;
    let (handle, view, _) = mount_window(cx, state);

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Notice 1".into(),
                    message: "First toast".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Notice 2".into(),
                    message: "Second toast".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Error,
                    title: "Notice 3".into(),
                    message: "Third toast".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let toast_stack = window
            .try_find("shale-toast-stack")
            .expect("toast stack should be visible");
        let pick_winner_3 = window
            .try_find("arena-pick-winner-3")
            .expect("4th Arena column Pick winner button should be visible");
        let continue_3 = window
            .try_find("arena-continue-chat-3")
            .expect("4th Arena column Continue button should be visible");
        let run_btn = window
            .try_find("arena-run-btn")
            .expect("Arena Run button should be visible");

        let toast_bounds = toast_stack.bounds();
        assert!(
            toast_bounds.bottom() <= pick_winner_3.bounds().top(),
            "toast stack bottom ({:?}) must sit above Arena column 4 Pick winner ({:?})",
            toast_bounds.bottom(),
            pick_winner_3.bounds().top()
        );
        assert!(
            toast_bounds.bottom() <= continue_3.bounds().top(),
            "toast stack bottom ({:?}) must sit above Arena column 4 Continue ({:?})",
            toast_bounds.bottom(),
            continue_3.bounds().top()
        );
        assert!(
            toast_bounds.bottom() <= run_btn.bounds().top(),
            "toast stack bottom ({:?}) must sit above Arena Run button ({:?})",
            toast_bounds.bottom(),
            run_btn.bounds().top()
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn toast_hover_pause_and_resume_survives_eviction_coalesce_and_expiry_shifts(
    cx: &mut TestAppContext,
) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    // 1. Eviction shift: hover id=2 (slot 1), push 4th toast evicting id=1 so id=2 shifts to slot 0,
    //    then move pointer away -> id=2 must unpause and auto-dismiss cleanly.
    let toast2_id = cx
        .update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
            view.update(cx, |v, cx| {
                for idx in 1..=3 {
                    v.apply_core_event(
                        CoreEvent::Notification {
                            level: NotificationLevel::Info,
                            title: format!("Toast {idx}"),
                            message: format!("Body {idx}"),
                        },
                        window,
                        cx,
                    );
                }
            });
            window.render_frame(cx);
            let toast2_id = view.read(cx).state().notifications[1].id;

            // Hover slot 1 (Toast 2) -> Toast 2 becomes paused.
            window.hover("shale-toast-1", cx);
            window.render_frame(cx);
            assert!(
                view.read(cx)
                    .state()
                    .notifications
                    .iter()
                    .find(|t| t.id == toast2_id)
                    .expect("Toast 2 present")
                    .paused,
                "hovering shale-toast-1 must pause Toast 2"
            );

            // Push Toast 4 -> evicts Toast 1; Toast 2 shifts to slot 0 and Toast 3 shifts to slot 1.
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::Notification {
                        level: NotificationLevel::Info,
                        title: "Toast 4".into(),
                        message: "Body 4".into(),
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            assert_eq!(view.read(cx).state().notifications[0].id, toast2_id);

            // Move pointer away from the toast stack -> Toast 2 must unpause (never orphaned).
            window.hover("mode-chat", cx);
            window.render_frame(cx);
            assert!(
                !view
                    .read(cx)
                    .state()
                    .notifications
                    .iter()
                    .find(|t| t.id == toast2_id)
                    .expect("Toast 2 still present before expiry")
                    .paused,
                "moving pointer away after eviction shift must unpause shifted Toast 2"
            );
            toast2_id
        })
        .unwrap();

    // Advance virtual clock by Info duration -> all 3 toasts including Toast 2 expire cleanly.
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_INFO_DURATION_MS,
        ));
    cx.run_until_parked();

    // 2. Coalescing reorder: hover Toast A at slot 0, coalesce Toast A to the end -> paused resets.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            view.read(cx)
                .state()
                .notifications
                .iter()
                .all(|t| t.id != toast2_id),
            "shifted Toast 2 must auto-dismiss after unhover"
        );
        assert!(view.read(cx).state().notifications.is_empty());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Coalesce A".into(),
                    message: "Same payload".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Other B".into(),
                    message: "Different payload".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let toast_a_id = view.read(cx).state().notifications[0].id;
        window.hover("shale-toast-0", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications[0].paused);

        // Coalesce Toast A -> moves to bottom and resets paused = false.
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Coalesce A".into(),
                    message: "Same payload".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications[1].id, toast_a_id);
        assert_eq!(view.read(cx).state().notifications[1].count, 2);
        assert!(
            !view.read(cx).state().notifications[1].paused,
            "coalesced toast moved to the end must reset paused = false"
        );
        window.hover("mode-chat", cx);
        window.render_frame(cx);
    })
    .unwrap();

    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_INFO_DURATION_MS,
        ));
    cx.run_until_parked();

    // 3. Expiry shift: Info (4s) at slot 0 + Warning (8s) at slot 1; hover slot 1 while slot 0
    //    expires -> Warning stays paused until pointer leaves, then auto-dismisses cleanly.
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.is_empty());

        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Fast Info".into(),
                    message: "Expires in 4s".into(),
                },
                window,
                cx,
            );
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Hovered Warning".into(),
                    message: "Expires in 8s".into(),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        window.hover("shale-toast-1", cx);
        window.render_frame(cx);
        assert!(!view.read(cx).state().notifications[0].paused);
        assert!(view.read(cx).state().notifications[1].paused);
    })
    .unwrap();

    // Advance 4s -> Info expires; Warning remains paused with full 8s remaining and shifts to slot 0.
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_INFO_DURATION_MS,
        ));
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        assert_eq!(
            view.read(cx).state().notifications[0].title,
            "Hovered Warning"
        );
        assert!(view.read(cx).state().notifications[0].paused);
        assert_eq!(
            view.read(cx).state().notifications[0].remaining_ms,
            Some(shale_ui::TOAST_WARNING_DURATION_MS)
        );

        // Move pointer away -> Warning must unpause even though it shifted from slot 1 to slot 0.
        window.hover("mode-chat", cx);
        window.render_frame(cx);
        assert!(
            !view.read(cx).state().notifications[0].paused,
            "moving pointer away after expiry shift must unpause Warning toast"
        );
    })
    .unwrap();

    // Advance 8s -> Warning expires cleanly and stack disappears.
    cx.background_executor
        .advance_clock(std::time::Duration::from_millis(
            shale_ui::TOAST_WARNING_DURATION_MS,
        ));
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(view.read(cx).state().notifications.is_empty());
        assert!(window.try_find("shale-toast-stack").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn long_toast_message_is_bounded_instead_of_growing_past_the_window(cx: &mut TestAppContext) {
    let (handle, view, _) = mount_window(cx, demo_showcase_state());

    cx.update_window(handle.into(), |_, window, cx| {
        let message = (0..60)
            .map(|idx| format!("MCP server `server-{idx}`: warning"))
            .collect::<Vec<_>>()
            .join("\n");
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::Notification {
                    level: NotificationLevel::Warning,
                    title: "Imported Cursor Config".into(),
                    message,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        let toast = window
            .try_find("shale-toast-0")
            .expect("toast should be visible")
            .bounds();
        assert!(toast.top() >= gpui_kit::px(0.), "{toast:?}");
        assert!(toast.size.height <= gpui_kit::px(300.), "{toast:?}");
        // The close button stays reachable.
        window.click("toast-dismiss-0", cx);
        assert!(view.read(cx).state().notifications.is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn dismissing_a_startup_notice_records_it(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.push_startup_notice(
        Some("legacy-database:old.db"),
        NotificationLevel::Warning,
        "Older Database Found",
        "old.db",
    );
    let (handle, view, commands) = mount_window(cx, state);

    cx.background_executor
        .advance_clock(std::time::Duration::from_secs(120));
    cx.run_until_parked();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
        window.click("toast-dismiss-0", cx);
        assert!(view.read(cx).state().notifications.is_empty());
    })
    .unwrap();
    assert!(commands.lock().unwrap().iter().any(|command| matches!(
        command,
        AppCommand::AcknowledgeStartupNotice { id } if id == "legacy-database:old.db"
    )));
}

#[gpui_kit::test]
fn issue_460_knowledge_disclosure_stays_until_closed_and_records_it(cx: &mut TestAppContext) {
    let mut state = demo_showcase_state();
    state.notifications.clear();
    let (handle, view, commands) = mount_window(cx, state);
    let notice = |provider_name: &str| CoreEvent::KnowledgeDisclosureRequired {
        provider_name: provider_name.into(),
    };
    let acknowledgements = || {
        let commands = commands.lock().unwrap();
        commands
            .iter()
            .filter(|c| matches!(c, AppCommand::AcknowledgeKnowledgeDisclosure))
            .count()
    };

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            // Repeated for a second message: still one notice.
            v.apply_core_event(notice("First"), window, cx);
            v.apply_core_event(notice("Second"), window, cx);
            assert_eq!(v.state().notifications.len(), 1);
            let message = &v.state().notifications[0].message;
            assert!(message.contains("Second"));
            assert!(message.contains("only for the open chat"));

            // Neither time nor newer toasts remove it.
            assert!(!v.state_mut().advance_notification_timers(3_600_000));
            for n in 0..4 {
                v.state_mut().push_notification(
                    NotificationLevel::Info,
                    format!("Other {n}"),
                    "message",
                );
            }
            cx.notify();
        });
        window.render_frame(cx);
        let notifications = &view.read(cx).state().notifications;
        assert_eq!(notifications.len(), 3);
        assert_eq!(
            notifications[0].title,
            "Knowledge Excerpts Leave This Device"
        );

        // Closing another toast does not count as closing the notice.
        window.click("toast-dismiss-2", cx);
        assert_eq!(acknowledgements(), 0);
        window.click("toast-dismiss-0", cx);
        assert_eq!(view.read(cx).state().notifications.len(), 1);
    })
    .unwrap();
    assert_eq!(acknowledgements(), 1);
}
