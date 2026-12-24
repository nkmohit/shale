use super::*;

use shale_app::{
    DeferredHotkeyDaemon, HotkeyRequestSender, MockHotkeyBackend, Platform, QUICK_ASK_SHORTCUT_ID,
    hotkey_event_to_core_event, parse_shortcut, persisted_quick_ask_shortcut,
};
use shale_core::{GlobalHotkeyState, GlobalHotkeyStatus};

async fn next_hotkey_status(rx: &mut CoreEventReceiver) -> GlobalHotkeyStatus {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::GlobalHotkeyStatusUpdated { status } => Some(status),
        _ => None,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotkey_commands_drive_the_single_ui_daemon_and_survive_restart() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let saved = AppPreferences {
        global_quick_ask_shortcut: "Alt+Space".into(),
        ..AppPreferences::default()
    };

    let (hotkey_requests, mut request_rx) = HotkeyRequestSender::channel();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            hotkey_requests: Some(hotkey_requests),
            ..base_test_config()
        },
    );
    wait_bootstrap(&mut rx).await;
    assert_eq!(
        persisted_quick_ask_shortcut(&store),
        shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT
    );
    handle
        .send(AppCommand::SavePreferences {
            preferences: saved,
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { .. }).then_some(())
    })
    .await;

    // Startup registers the saved shortcut, not the built-in default.
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (daemon, mut ui_hotkey_rx) = DeferredHotkeyDaemon::spawn_with_factory_and_shortcut(
        move || Box::new(backend),
        &persisted_quick_ask_shortcut(&store),
    );
    let server = Arc::clone(&daemon);
    let serving = tokio::task::spawn_blocking(move || {
        while let Some(request) = request_rx.blocking_recv() {
            server.handle_request(request);
        }
    });

    // Refresh reports the live daemon and does not grab the shortcut again.
    handle.send(AppCommand::RefreshGlobalHotkeyStatus).unwrap();
    let status = next_hotkey_status(&mut rx).await;
    assert_eq!(status.state, GlobalHotkeyState::Active);
    assert_eq!(status.shortcut, "Alt+Space");
    assert!(controller.unregister_history().is_empty());

    // Two quick rebinds apply and report in order.
    for shortcut in ["Ctrl+Alt+J", "Ctrl+Alt+K"] {
        handle
            .send(AppCommand::RebindGlobalShortcut {
                shortcut: shortcut.into(),
            })
            .unwrap();
    }
    for shortcut in ["Ctrl+Alt+J", "Ctrl+Alt+K"] {
        let status = next_hotkey_status(&mut rx).await;
        assert_eq!(status.state, GlobalHotkeyState::Active);
        assert_eq!(status.shortcut, shortcut);
    }

    // The new shortcut reaches the UI receiver and the old one is released.
    assert!(!controller.simulate_shortcut_press(parse_shortcut("Alt+Space").unwrap(), None));
    assert!(controller.simulate_shortcut_press(parse_shortcut("Ctrl+Alt+K").unwrap(), None));
    let event = ui_hotkey_rx.try_recv().expect("UI hotkey event");
    assert_eq!(
        hotkey_event_to_core_event(event),
        Some(CoreEvent::QuickAskTriggered)
    );
    assert_eq!(controller.active_bindings().len(), 1);
    assert_eq!(controller.active_bindings()[0].id, QUICK_ASK_SHORTCUT_ID);

    // Engine shutdown leaves teardown to the daemon's owner.
    handle.shutdown_and_wait().await;
    assert_eq!(controller.stopped_count(), 0);
    serving.await.unwrap();
    assert_eq!(daemon.shutdown_and_wait(Duration::from_secs(2)), Ok(true));
    assert_eq!(controller.stopped_count(), 1);
}

#[tokio::test]
async fn hotkey_commands_without_a_daemon_report_inactive() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        base_test_config(),
    );
    handle
        .send(AppCommand::RebindGlobalShortcut {
            shortcut: "Ctrl+Alt+K".into(),
        })
        .unwrap();
    let status = next_hotkey_status(&mut rx).await;
    assert_eq!(status.state, GlobalHotkeyState::Inactive);
    assert_eq!(status.shortcut, "Ctrl+Alt+K");
    assert!(status.diagnostic.is_some());
    handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_rebind_is_not_saved_and_the_working_shortcut_survives_restart() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (hotkey_requests, mut request_rx) = HotkeyRequestSender::channel();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            hotkey_requests: Some(hotkey_requests),
            ..base_test_config()
        },
    );
    wait_bootstrap(&mut rx).await;
    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                keep_in_tray: true,
                ..AppPreferences::default()
            },
        })
        .unwrap();

    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    controller.inject_external_conflict(parse_shortcut("Ctrl+Alt+J").unwrap(), "other-app");
    let (daemon, _ui_hotkey_rx) = DeferredHotkeyDaemon::spawn_with_factory_and_shortcut(
        move || Box::new(backend),
        &persisted_quick_ask_shortcut(&store),
    );
    let server = Arc::clone(&daemon);
    let serving = tokio::task::spawn_blocking(move || {
        while let Some(request) = request_rx.blocking_recv() {
            server.handle_request(request);
        }
    });

    // An accepted rebind is saved before its status arrives, next to the other preferences.
    let rebind = |shortcut: &str| {
        handle
            .send(AppCommand::RebindGlobalShortcut {
                shortcut: shortcut.into(),
            })
            .unwrap();
    };
    rebind("Ctrl+Alt+K");
    let loaded = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences.global_quick_ask_shortcut == "Ctrl+Alt+K" =>
        {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert!(loaded.keep_in_tray);
    assert_eq!(
        next_hotkey_status(&mut rx).await.state,
        GlobalHotkeyState::Active
    );
    assert_eq!(persisted_quick_ask_shortcut(&store), "Ctrl+Alt+K");

    // Held by another application, then reserved by the system.
    for rejected in ["Ctrl+Alt+J", "Ctrl+Alt+F5"] {
        rebind(rejected);
        assert_eq!(
            next_hotkey_status(&mut rx).await.state,
            GlobalHotkeyState::Error
        );
        assert_eq!(persisted_quick_ask_shortcut(&store), "Ctrl+Alt+K");
    }

    handle.shutdown_and_wait().await;
    serving.await.unwrap();
    assert_eq!(daemon.shutdown_and_wait(Duration::from_secs(2)), Ok(true));

    // After a restart the last working shortcut is bound.
    let (backend, controller) = MockHotkeyBackend::new(Platform::Linux);
    let (restarted, _rx) =
        DeferredHotkeyDaemon::pending_with_shortcut(&persisted_quick_ask_shortcut(&store));
    restarted.start_inline_with_factory(move || Box::new(backend));
    assert!(controller.simulate_shortcut_press(parse_shortcut("Ctrl+Alt+K").unwrap(), None));
}

#[test]
fn saved_shortcut_survives_another_unreadable_preference() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    store
        .set_setting(
            "ui.preferences.v1",
            r#"{"active_provider":"some_future_provider","global_quick_ask_shortcut":"Ctrl+Alt+K"}"#,
        )
        .unwrap();
    assert_eq!(persisted_quick_ask_shortcut(&store), "Ctrl+Alt+K");
}
