//! Loading and saving of the persisted preferences blob (`ui.preferences.v1`).
//!
//! All engine code reads and writes the blob through this module, so that a partially
//! unreadable blob never costs the user their readable settings or the original data.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{AppPreferences, CoreEvent, DecodedPreferences, NotificationLevel, StoredData};
use shale_store::{Store, StoreResult};

use super::settings::handle_save_preferences;
use super::*;

/// Key in `app_settings` storing versioned user workspace preferences.
pub(super) use shale_store::sync::PREFERENCES_SETTING_KEY;

/// Key in `app_settings` keeping the most recent preferences blob that could not be fully
/// read, copied verbatim just before it was replaced.
pub(super) use shale_store::sync::UNREADABLE_PREFERENCES_BACKUP_KEY;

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
    store
        .update_preferences(|stored| {
            stored.clone_from(preferences);
            Ok(())
        })
        .map(drop)
}

/// Reads the stored preferences, or those of a new profile when none were saved yet. Returns `None`
/// after telling the user when the database could not be read.
async fn read_preferences_or_report(state: &Arc<EngineState>) -> Option<DecodedPreferences> {
    let store = Arc::clone(&state.store);
    let error = match tokio::task::spawn_blocking(move || read_preferences(&store)).await {
        Ok(Ok(decoded)) => {
            return Some(decoded.unwrap_or_else(|| {
                let mut preferences = AppPreferences::for_new_profile();
                preferences.max_tool_rounds = u32::try_from(state.config.max_tool_rounds)
                    .unwrap_or(u32::MAX)
                    .clamp(
                        shale_core::MIN_MAX_TOOL_ROUNDS,
                        shale_core::MAX_MAX_TOOL_ROUNDS,
                    );
                DecodedPreferences {
                    preferences,
                    unreadable_fields: Vec::new(),
                }
            }));
        }
        Ok(Err(err)) => err.to_string(),
        Err(err) => err.to_string(),
    };
    state.report_persistence_error("Failed to load saved settings", error);
    None
}

/// Loads the stored preferences into the engine and emits them to the UI, telling the user
/// about any setting that had to be reset. Never writes to the store.
///
/// Returns `false`, leaving [`EngineState::preferences_loaded`] unset, when the database
/// could not be read.
pub(super) async fn load_preferences(state: &Arc<EngineState>) -> bool {
    let Some(DecodedPreferences {
        preferences,
        unreadable_fields,
    }) = read_preferences_or_report(state).await
    else {
        // The windows must not wait for them without a word.
        state.report_unreadable(
            StoredData::Preferences,
            "the database could not be read".into(),
        );
        return false;
    };

    if let Ok(mut saved) = state.saved_always_allow.lock() {
        *saved = SavedAlwaysAllow::from_preferences(&preferences);
    }
    state.choose_voice_settings(preferences.voice.clone());
    state.set_cached_preferences(&preferences);
    state.resize_ollama_catalogs();
    state.preferences_loaded.store(true, Ordering::SeqCst);
    state.emit_preferences(preferences);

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

/// Takes over preferences that a sync or an import has written, and tells every window if they
/// differ. Must run on [`LaneKey::Preferences`], behind any save that is under way, so that an
/// older value is never announced after a newer one.
pub(super) async fn reload_preferences(state: &Arc<EngineState>) {
    if !state.preferences_loaded.load(Ordering::SeqCst) {
        load_preferences(state).await;
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || read_preferences(&store)).await {
        Ok(Ok(Some(DecodedPreferences {
            mut preferences, ..
        }))) => {
            // Neither of the two changes grants or web search, and what the user withdrew or
            // turned off can still be on disk.
            state.use_saved_always_allow(&mut preferences);
            state.keep_latest_web_search(&mut preferences);
            if preferences != state.preferences_with_saved_always_allow() {
                state.cache_saved_preferences(&mut preferences);
                state.emit_preferences(preferences);
                state.reevaluate_monthly_spend_guardrail_from_cache();
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => state.report_persistence_error("Failed to reload preferences", err),
        Err(err) => tracing::error!(error = %err, "reload preferences panicked"),
    }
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
         Check them in Settings. To keep the original values, update Shale before you change \
         a setting. After a change, the original is kept in the local database as \
         `{UNREADABLE_PREFERENCES_BACKUP_KEY}`."
    )
}

/// Changes the stored preferences and nothing else in them. All edits of single settings go
/// through here, except tool grants.
///
/// Starts from the stored row, so that no outdated copy can bring back an older value or a
/// withdrawn tool grant. When the row cannot be read, nothing is saved and the user is told.
/// After a failed edit, the windows are shown the stored preferences again.
/// Returns whether the edit was saved.
/// Must run on [`LaneKey::Preferences`], which keeps other writers out between the read and
/// the write.
pub(super) async fn edit_stored_preferences(
    state: &Arc<EngineState>,
    edit: impl FnOnce(&mut AppPreferences),
) -> bool {
    let stored = if ensure_preferences_loaded(state).await {
        read_preferences_or_report(state).await
    } else {
        None
    };
    let Some(DecodedPreferences {
        mut preferences, ..
    }) = stored
    else {
        state.emit(CoreEvent::PreferencesNotSaved);
        notify_not_saved_after_failed_read(state);
        state.show_last_known_preferences();
        return false;
    };
    state.use_saved_always_allow(&mut preferences);
    state.keep_latest_web_search(&mut preferences);
    let web_search_before = preferences.web_search.clone();
    let base = Box::new(preferences.clone());
    edit(&mut preferences);
    if preferences.web_search != web_search_before {
        // The save takes these settings from the cache.
        state.apply_web_search_preference(&preferences);
    }
    let saved = handle_save_preferences(state, preferences, Some(base)).await;
    if !saved {
        state.show_last_known_preferences();
    }
    saved
}

/// Saves what the user changed in a window that has not received the stored preferences yet:
/// the step from each of `states` to the next.
pub(super) async fn handle_save_preference_changes(
    state: &Arc<EngineState>,
    states: &[AppPreferences],
) {
    edit_stored_preferences(state, |preferences| {
        for step in states.windows(2) {
            preferences.apply_changes(&step[0], &step[1]);
        }
    })
    .await;
}

/// Applies `changes`, oldest first, to the stored preferences once the engine has stopped.
///
/// For edits made so shortly before quitting that the engine could not save them any more.
/// Every other setting keeps its stored value. When the stored preferences cannot be read,
/// nothing is saved, because the rest would be replaced by defaults.
pub fn save_preference_changes_after_shutdown(
    store: &Store,
    changes: &[shale_core::PreferenceChange],
) -> StoreResult<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut preferences = read_preferences(store)?
        .map(|decoded| decoded.preferences)
        .unwrap_or_else(AppPreferences::for_new_profile);
    for change in changes {
        change.apply_to(&mut preferences);
    }
    preferences.sanitize();
    write_preferences(store, &preferences)
}

/// Answers a full snapshot that was sent before the stored preferences were loaded. It holds
/// defaults plus one change, so saving it would wipe the stored settings. They are loaded
/// instead, and the user is asked to repeat the change.
pub(super) async fn reject_change_based_on_defaults(state: &Arc<EngineState>) {
    state.emit(CoreEvent::PreferencesNotSaved);
    if ensure_preferences_loaded(state).await {
        state.notify(
            NotificationLevel::Warning,
            "Setting Not Saved",
            "It was changed before your saved settings were loaded. Please change it again.",
        );
    } else {
        notify_not_saved_after_failed_read(state);
    }
}

fn notify_not_saved_after_failed_read(state: &EngineState) {
    state.notify(
        NotificationLevel::Warning,
        "Setting Not Saved",
        "Your saved settings could not be read, so they were left unchanged. Please try again.",
    );
}

/// Sends the stored preferences to a window that just opened.
///
/// When they cannot be read the window gets none. It then keeps sending only its changes
/// ([`shale_core::AppCommand::SavePreferenceChanges`]), which cannot overwrite the rest.
pub(super) async fn send_preferences_to_new_window(state: &Arc<EngineState>) {
    if !state.preferences_loaded.load(Ordering::SeqCst) {
        load_preferences(state).await;
        return;
    }
    if let Some(DecodedPreferences {
        mut preferences, ..
    }) = read_preferences_or_report(state).await
    {
        state.use_saved_always_allow(&mut preferences);
        // Its latest change may still be waiting to be saved.
        state.keep_latest_web_search(&mut preferences);
        state.emit_preferences(preferences);
    }
}

/// Returns `true` once the stored preferences are loaded, retrying a load that failed at
/// startup.
pub(super) async fn ensure_preferences_loaded(state: &Arc<EngineState>) -> bool {
    state.preferences_loaded.load(Ordering::SeqCst) || load_preferences(state).await
}

impl EngineState {
    /// Sends every window the preferences as they were last read or saved, so that none keeps
    /// showing a change that was not saved. Before the load there is nothing to show.
    pub(super) fn show_last_known_preferences(&self) {
        if self.preferences_loaded.load(Ordering::SeqCst) {
            self.emit_preferences(self.preferences_with_saved_always_allow());
        }
    }
}
