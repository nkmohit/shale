use super::*;

use shale_core::{Conversation, Message, SyncStatus};

const PASSPHRASE: &str = "correct horse battery";

struct Device {
    store: Arc<Store>,
    handle: shale_app::EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
}

impl Device {
    async fn start(dir: &std::path::Path, name: &str) -> Self {
        let secrets = Arc::new(MemorySecretStore::new());
        let store =
            Arc::new(Store::open(dir.join(name).join("shale.db"), secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store),
            secrets,
            base_test_config(),
        );
        wait_bootstrap(&mut rx).await;
        Self { store, handle, rx }
    }

    fn enable(&self, folder: &std::path::Path, passphrase: &str) {
        self.handle
            .send(AppCommand::EnableSync {
                folder_path: folder.to_str().unwrap().to_owned(),
                passphrase: SecretKey::new(passphrase),
            })
            .unwrap();
    }

    async fn notification(&mut self, wanted: &str) -> (NotificationLevel, String) {
        recv_until(&mut self.rx, Duration::from_secs(60), |ev| match ev {
            CoreEvent::Notification {
                level,
                title,
                message,
            } if title == wanted => Some((level, message)),
            _ => None,
        })
        .await
    }

    async fn idle_status(&mut self) -> SyncStatus {
        recv_until(&mut self.rx, Duration::from_secs(60), |ev| match ev {
            CoreEvent::SyncStatusChanged { status } if !status.in_progress => Some(status),
            _ => None,
        })
        .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_runs_between_two_engines_and_reports_through_events() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("shared");
    std::fs::create_dir(&folder).unwrap();
    let mut a = Device::start(dir.path(), "a").await;
    let mut b = Device::start(dir.path(), "b").await;

    // Off by default: asking for a sync does nothing.
    a.handle.send(AppCommand::SyncNow).unwrap();
    let conversation = Conversation::new("From A");
    a.store.create_conversation(&conversation).unwrap();
    let prompt = Message::user(conversation.id, None, "hello");
    a.store.insert_message(&prompt).unwrap();
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);

    a.enable(&folder, PASSPHRASE);
    let (level, _) = a.notification("Sync Complete").await;
    assert_eq!(level, NotificationLevel::Success);
    let status = a.idle_status().await;
    assert!(status.last_synced_at.is_some() && status.problem.is_none());

    b.enable(&folder, "wrong horse battery");
    let (level, message) = b.notification("Sync Not Turned On").await;
    assert_eq!(level, NotificationLevel::Error);
    assert!(!message.contains("wrong horse"));

    b.enable(&folder, PASSPHRASE);
    let synced = recv_until(&mut b.rx, Duration::from_secs(60), |ev| match ev {
        CoreEvent::ConversationsSynced { conversation_ids } => Some(conversation_ids),
        _ => None,
    })
    .await;
    assert_eq!(synced, vec![conversation.id]);
    b.notification("Sync Complete").await;
    b.idle_status().await;

    // The merged chat loads through the ordinary path, and a later merge is
    // not hidden by the tree cached here.
    let load = |device: &Device| {
        device
            .handle
            .send(AppCommand::SelectConversation {
                conversation_id: conversation.id,
            })
            .unwrap();
    };
    load(&b);
    let first = recv_until(&mut b.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.len()),
        _ => None,
    })
    .await;
    assert_eq!(first, 1);
    a.store
        .insert_message(&Message::user(conversation.id, Some(prompt.id), "more"))
        .unwrap();
    for device in [&mut a, &mut b] {
        device.handle.send(AppCommand::SyncNow).unwrap();
        device.notification("Sync Complete").await;
        device.idle_status().await;
    }
    load(&b);
    let second = recv_until(&mut b.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.len()),
        _ => None,
    })
    .await;
    assert_eq!(second, 2);

    // A folder that disappears is an error, not a deletion.
    std::fs::rename(&folder, dir.path().join("unplugged")).unwrap();
    b.handle.send(AppCommand::SyncNow).unwrap();
    let (level, _) = b.notification("Sync Failed").await;
    assert_eq!(level, NotificationLevel::Error);
    assert!(b.idle_status().await.problem.is_some());
    assert!(b.store.conversation_exists(conversation.id).unwrap());

    b.handle.send(AppCommand::DisableSync).unwrap();
    b.notification("Sync Turned Off").await;
    assert_eq!(b.idle_status().await, SyncStatus::default());

    a.handle.shutdown_and_wait().await;
    b.handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sync_does_not_report_success_while_files_are_missing() {
    let dir = tempdir().unwrap();
    let folder = dir.path().join("shared");
    std::fs::create_dir(&folder).unwrap();
    let mut a = Device::start(dir.path(), "a").await;
    let mut b = Device::start(dir.path(), "b").await;
    a.enable(&folder, PASSPHRASE);
    a.notification("Sync Complete").await;

    // The cloud client has announced this file but not downloaded it.
    let devices = folder.join("shale-sync/devices");
    let log = std::fs::read_dir(devices).unwrap().next().unwrap().unwrap();
    let file = std::fs::read_dir(log.path()).unwrap().next().unwrap();
    let file = file.unwrap().path();
    let name = file.file_name().unwrap().to_str().unwrap();
    std::fs::rename(&file, file.with_file_name(format!(".{name}.icloud"))).unwrap();

    b.enable(&folder, PASSPHRASE);
    let (level, message) = b.notification("Sync Waiting for Files").await;
    assert_eq!(level, NotificationLevel::Warning);
    assert!(message.contains("not up to date"), "{message}");
    let status = b.idle_status().await;
    assert_eq!((status.waiting_devices, status.last_synced_at), (1, None));

    a.handle.shutdown_and_wait().await;
    b.handle.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn saving_from_a_window_keeps_preferences_it_has_not_seen_yet() {
    let dir = tempdir().unwrap();
    let mut device = Device::start(dir.path(), "a").await;
    // A merge writes to the database first and tells the window afterwards.
    device
        .store
        .update_preferences(|stored| {
            stored.send_mode = SendMode::ModEnterSends;
            stored.monthly_budget_usd = 99.5;
            Ok(())
        })
        .unwrap();
    let shown = AppPreferences::default();
    device
        .handle
        .send(AppCommand::SavePreferences {
            preferences: AppPreferences {
                sidebar_collapsed: true,
                ..shown.clone()
            },
            base: Some(Box::new(shown)),
        })
        .unwrap();
    let saved = recv_until(&mut device.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if preferences.sidebar_collapsed => {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert_eq!(saved.send_mode, SendMode::ModEnterSends);
    assert!((saved.monthly_budget_usd - 99.5).abs() < f64::EPSILON);

    // The budget command has the same duty.
    device
        .store
        .update_preferences(|stored| {
            stored.reduced_motion = true;
            Ok(())
        })
        .unwrap();
    device
        .handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 30.0,
            warning_pct: None,
            confirm_over_budget: None,
        })
        .unwrap();
    let saved = recv_until(&mut device.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if preferences.monthly_budget_usd < 31.0 => {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert!(saved.reduced_motion && saved.sidebar_collapsed);
    let stored = device.store.update_preferences(|_| Ok(())).unwrap();
    assert_eq!(stored, saved);
    device.handle.shutdown_and_wait().await;
}
