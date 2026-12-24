//! New profiles follow the system's light or dark setting. Profiles from before that setting
//! existed keep their theme (#670).

use shale_app::persisted_startup_preferences;

use super::helpers::*;
use super::*;

async fn follows_system(store: Store) -> bool {
    let store = Arc::new(store);
    let at_startup = persisted_startup_preferences(&store).theme_follows_system;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::new(MemorySecretStore::new()),
        test_engine_config(),
    );
    let mut loaded = Vec::new();
    for new_window in [false, true] {
        if new_window {
            handle.send(AppCommand::SyncWindowState).unwrap();
        }
        loaded.push(
            recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::PreferencesLoaded { preferences } => {
                    Some(preferences.theme_follows_system)
                }
                _ => None,
            })
            .await,
        );
    }
    handle.shutdown_and_wait().await;
    assert_eq!(loaded, [at_startup, at_startup]);
    at_startup
}

#[tokio::test]
async fn only_a_new_profile_follows_the_system() {
    let new_store = || Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    assert!(follows_system(new_store()).await);

    let existing = new_store();
    existing
        .set_setting_json(
            "ui.preferences.v1",
            &serde_json::json!({ "active_theme_name": "Shale Dark", "is_dark": true }),
        )
        .unwrap();
    assert!(!follows_system(existing).await);
}
