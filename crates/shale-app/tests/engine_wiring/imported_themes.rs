//! Restoring imported Zed themes at startup and in new windows (#549).

use serde_json::{Value, json};
use shale_core::ShaleThemeTokens;

use super::*;

const THEMES_KEY: &str = "ui.imported_themes_json";
const PREFERENCES_KEY: &str = "ui.preferences.v1";

fn named_theme(name: &str) -> ShaleThemeTokens {
    let mut theme = ShaleThemeTokens::shale_dark();
    theme.name = name.into();
    theme
}

fn store_with(themes: &Value, active_theme_name: &str, is_dark: bool) -> Arc<Store> {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
    store.set_setting_json(THEMES_KEY, themes).unwrap();
    let preferences = AppPreferences {
        active_theme_name: active_theme_name.into(),
        is_dark,
        ..AppPreferences::default()
    };
    store
        .set_setting_json(PREFERENCES_KEY, &preferences)
        .unwrap();
    Arc::new(store)
}

fn spawn_engine(
    store: &Arc<Store>,
) -> (shale_app::EngineHandle, mpsc::UnboundedReceiver<CoreEvent>) {
    ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(store),
        Arc::new(MemorySecretStore::new()),
        base_test_config(),
    )
}

/// Returns the names of the themes received before the next `PreferencesLoaded`.
async fn themes_before_preferences(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> Vec<String> {
    let mut names = Vec::new();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThemesImported { themes } => {
            names.extend(themes.into_iter().map(|theme| theme.name));
            None
        }
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;
    names
}

async fn theme_warning(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> String {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
            ..
        } if title == "Theme Unavailable" => Some(message),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn themes_are_emitted_before_preferences_at_startup_and_in_new_windows() {
    let themes = json!([named_theme("My Imported Theme")]);
    let store = store_with(&themes, "My Imported Theme", true);
    let (handle, mut rx) = spawn_engine(&store);
    assert_eq!(
        themes_before_preferences(&mut rx).await,
        ["My Imported Theme"]
    );

    handle.send(AppCommand::SyncWindowState).unwrap();
    assert_eq!(
        themes_before_preferences(&mut rx).await,
        ["My Imported Theme"]
    );
    handle.shutdown_and_wait().await;

    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(&event, CoreEvent::Notification { title, .. } if title == "Theme Unavailable"),
            "a restored theme must not trigger the fallback warning"
        );
    }
}

#[tokio::test]
async fn unreadable_active_theme_warns_and_keeps_the_other_themes_and_stored_data() {
    let mut unreadable = serde_json::to_value(named_theme("Future Theme")).unwrap();
    unreadable["appearance"] = json!("sepia");
    let themes = json!([named_theme("Good Theme"), unreadable]);
    let store = store_with(&themes, "Future Theme", false);
    let (handle, mut rx) = spawn_engine(&store);

    assert_eq!(themes_before_preferences(&mut rx).await, ["Good Theme"]);
    let message = theme_warning(&mut rx).await;
    assert!(message.contains("Future Theme"), "{message}");
    assert!(message.contains("Shale Light"), "{message}");

    let import = |name: &str| AppCommand::ImportZedTheme {
        json: json!({
            "name": "Family",
            "themes": [{
                "name": name,
                "appearance": "dark",
                "style": { "background": "#111111", "text": "#eeeeee" }
            }]
        })
        .to_string(),
    };
    let stored = || {
        store
            .get_setting_json::<Vec<Value>>(THEMES_KEY)
            .unwrap()
            .unwrap()
    };

    // Importing still works next to the unreadable entry and does not delete it.
    handle.send(import("Another Theme")).unwrap();
    assert_eq!(imported_names(&mut rx).await, ["Another Theme"]);
    assert_eq!(stored().len(), 3);
    assert!(stored().contains(&unreadable));

    // Importing the broken theme again repairs it.
    handle.send(import("Future Theme")).unwrap();
    assert_eq!(imported_names(&mut rx).await, ["Future Theme"]);
    assert_eq!(stored().len(), 3);
    assert!(!stored().contains(&unreadable));
    handle.shutdown_and_wait().await;
}

async fn imported_names(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> Vec<String> {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThemesImported { themes } => {
            Some(themes.into_iter().map(|theme| theme.name).collect())
        }
        _ => None,
    })
    .await
}

#[tokio::test]
async fn damaged_theme_list_still_loads_preferences_and_warns() {
    let store = store_with(&json!({ "not": "a list" }), "My Imported Theme", true);
    let (handle, mut rx) = spawn_engine(&store);
    assert!(themes_before_preferences(&mut rx).await.is_empty());
    assert!(theme_warning(&mut rx).await.contains("Shale Dark"));
    handle.shutdown_and_wait().await;
}
