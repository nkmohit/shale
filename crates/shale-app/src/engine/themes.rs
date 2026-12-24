//! Loading and merging of the persisted imported Zed themes (`ui.imported_themes_json`).
//!
//! Themes are decoded one by one, so that a single entry this build cannot read (for example
//! one written by a newer version) never hides the other imported themes or gets deleted.

use std::collections::BTreeMap;

use serde_json::Value;
use shale_core::{CoreEvent, NotificationLevel, ShaleThemeTokens, is_builtin_theme_name};
use shale_store::{Store, StoreResult};

use super::*;

/// Reads every stored imported theme that still parses, logging the ones that do not.
/// Fails only when the database cannot be read or the setting is not a JSON array.
pub(super) fn read_imported_themes(store: &Store) -> StoreResult<Vec<ShaleThemeTokens>> {
    let entries = store
        .get_setting_json::<Vec<Value>>(IMPORTED_THEMES_SETTING_KEY)?
        .unwrap_or_default();
    let mut themes = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = stored_theme_name(&entry).map(str::to_owned);
        match serde_json::from_value::<ShaleThemeTokens>(entry) {
            Ok(theme) => themes.push(theme),
            Err(err) => tracing::warn!(
                theme = name.as_deref().unwrap_or("<unnamed>"),
                error = %err,
                "skipping an imported theme that could not be read"
            ),
        }
    }
    Ok(themes)
}

/// Adds `imported` to the stored themes, replacing those with the same name. Stored entries
/// that this build cannot read are kept verbatim unless they are replaced.
pub(super) fn merge_imported_themes(
    store: &Store,
    imported: &[ShaleThemeTokens],
) -> StoreResult<()> {
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    let mut unnamed = Vec::new();
    for entry in store
        .get_setting_json::<Vec<Value>>(IMPORTED_THEMES_SETTING_KEY)?
        .unwrap_or_default()
    {
        match stored_theme_name(&entry).map(str::to_owned) {
            Some(name) => {
                by_name.insert(name, entry);
            }
            None => unnamed.push(entry),
        }
    }
    for theme in imported {
        by_name.insert(theme.name.clone(), serde_json::to_value(theme)?);
    }
    let merged: Vec<Value> = by_name.into_values().chain(unnamed).collect();
    store.set_setting_json(IMPORTED_THEMES_SETTING_KEY, &merged)
}

fn stored_theme_name(entry: &Value) -> Option<&str> {
    entry.get("name").and_then(Value::as_str)
}

/// Loads the imported themes at startup and emits them to the UI. A failure is logged and
/// treated as "no imported themes".
pub(super) async fn load_imported_themes(state: &Arc<EngineState>) -> Vec<ShaleThemeTokens> {
    let store = Arc::clone(&state.store);
    let themes = match tokio::task::spawn_blocking(move || read_imported_themes(&store)).await {
        Ok(Ok(themes)) => themes,
        Ok(Err(err)) => {
            tracing::warn!(
                error = %err,
                "failed to load persisted Zed themes during bootstrap"
            );
            Vec::new()
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                "blocking task panicked while loading persisted Zed themes"
            );
            Vec::new()
        }
    };
    if !themes.is_empty() {
        state.emit(CoreEvent::ThemesImported {
            themes: themes.clone(),
        });
    }
    themes
}

/// Warns the user when the preferred theme is neither built in nor among the `available`
/// imported ones. The UI then shows Shale Dark or Shale Light. The saved preference is left
/// alone, so the theme returns if it becomes readable again.
pub(super) fn warn_if_active_theme_missing(
    state: &EngineState,
    preferences: &AppPreferences,
    available: &[ShaleThemeTokens],
) {
    let chosen = if preferences.theme_follows_system {
        vec![
            (preferences.system_light_theme.as_str(), false),
            (preferences.system_dark_theme.as_str(), true),
        ]
    } else {
        vec![(preferences.active_theme_name.as_str(), preferences.is_dark)]
    };
    let missing = chosen.into_iter().find(|(name, _)| {
        !is_builtin_theme_name(name) && !available.iter().any(|theme| theme.name == *name)
    });
    let Some((active, is_dark)) = missing else {
        return;
    };
    let fallback = if is_dark { "Shale Dark" } else { "Shale Light" };
    tracing::warn!(
        theme = active,
        fallback,
        "active theme is not available; using a built-in one"
    );
    state.notify(
        NotificationLevel::Warning,
        "Theme Unavailable",
        format!(
            "The imported theme \"{active}\" could not be loaded, so {fallback} is used instead. \
             You can choose another theme in Settings."
        ),
    );
}
