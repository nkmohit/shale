//! Loading and saving of the persisted preferences blob (`ui.preferences.v1`).
//!
//! All engine code reads and writes the blob through this module, so that a partially
//! unreadable blob never costs the user their readable settings or the original data.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{AppPreferences, CoreEvent, DecodedPreferences, NotificationLevel};
use shale_store::{Store, StoreResult};

use super::*;

/// Key in `app_settings` storing versioned user workspace preferences.
pub(super) const PREFERENCES_SETTING_KEY: &str = "ui.preferences.v1";

/// Key in `app_settings` keeping the most recent preferences blob that could not be fully
/// read, copied verbatim just before it was replaced.
pub(super) const UNREADABLE_PREFERENCES_BACKUP_KEY: &str = "ui.preferences.v1.unreadable";

/// Maximum number of reset settings listed by name in the recovery notification.
const MAX_LISTED_UNREADABLE_FIELDS: usize = 5;

/// Reads the stored preferences, recovering every readable field. Returns `None` when none
/// were saved yet, and an error only when the database itself could not be read.
pub(super) fn read_preferences(store: &Store) -> StoreResult<Option<DecodedPreferences>> {
    Ok(store
        .get_setting(PREFERENCES_SETTING_KEY)?
        .map(|raw| AppPreferences::decode_stored(&raw)))
}

/// Replaces the stored preferences. If the current blob is not fully readable, it is first
/// copied to [`UNREADABLE_PREFERENCES_BACKUP_KEY`]; when that copy fails, nothing is replaced.
pub(super) fn write_preferences(store: &Store, preferences: &AppPreferences) -> StoreResult<()> {
    if let Some(raw) = store.get_setting(PREFERENCES_SETTING_KEY)?
        && !AppPreferences::decode_stored(&raw)
            .unreadable_fields
            .is_empty()
    {
        store.set_setting(UNREADABLE_PREFERENCES_BACKUP_KEY, &raw)?;
    }
    store.set_setting_json(PREFERENCES_SETTING_KEY, preferences)
}

/// Loads the stored preferences into the engine and emits them to the UI, telling the user
/// about any setting that had to be reset. Never writes to the store.
///
/// Returns `false`, leaving [`EngineState::preferences_loaded`] unset, when the database
/// could not be read.
pub(super) async fn load_preferences(state: &Arc<EngineState>) -> bool {
    let store = Arc::clone(&state.store);
    let decoded = match tokio::task::spawn_blocking(move || read_preferences(&store)).await {
        Ok(Ok(decoded)) => decoded,
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to load saved settings", err);
            return false;
        }
        Err(err) => {
            state.report_persistence_error("Loading saved settings failed", err);
            return false;
        }
    };
    let (preferences, unreadable_fields) = decoded.map_or_else(
        || (AppPreferences::default(), Vec::new()),
        |decoded| (decoded.preferences, decoded.unreadable_fields),
    );

    if let Ok(mut saved) = state.saved_always_allow.lock() {
        saved.clone_from(&preferences.always_allow_tools);
    }
    state.set_cached_preferences(&preferences);
    state.sync_saved_always_allow_to_mcp();
    state.preferences_loaded.store(true, Ordering::SeqCst);
    state.emit(CoreEvent::PreferencesLoaded { preferences });

    if !unreadable_fields.is_empty() {
        // Log names only: the values can hold private text such as a system prompt.
        tracing::warn!(
            fields = ?unreadable_fields,
            "some stored preferences could not be read and were reset"
        );
        state.notify(
            NotificationLevel::Warning,
            "Some Settings Could Not Be Read",
            unreadable_fields_message(&unreadable_fields),
        );
    }
    true
}

fn unreadable_fields_message(fields: &[String]) -> String {
    let listed = fields
        .iter()
        .take(MAX_LISTED_UNREADABLE_FIELDS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let more = match fields.len().saturating_sub(MAX_LISTED_UNREADABLE_FIELDS) {
        0 => String::new(),
        hidden => format!(" and {hidden} more"),
    };
    format!(
        "Reset to safe values: {listed}{more}. They may come from a newer version of Shale. \
         The stored settings stay unchanged until you change a setting, and the original is \
         then kept in the local database as `{UNREADABLE_PREFERENCES_BACKUP_KEY}`."
    )
}

/// Returns `true` once the stored preferences are loaded, retrying a load that failed at
/// startup.
pub(super) async fn ensure_preferences_loaded(state: &Arc<EngineState>) -> bool {
    state.preferences_loaded.load(Ordering::SeqCst) || load_preferences(state).await
}
