//! Loading and saving of the persisted preferences blob (`ui.preferences.v1`).
//!
//! All engine code reads and writes the blob through this module, so that a partially
//! unreadable blob never costs the user their readable settings or the original data.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{AppPreferences, CoreEvent, DecodedPreferences, NotificationLevel};
use shale_store::{Store, StoreResult};

use super::settings::handle_save_preferences;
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

/// Reads the stored preferences, or the defaults when none were saved yet. Returns `None`
/// after telling the user when the database could not be read.
async fn read_preferences_or_report(state: &Arc<EngineState>) -> Option<DecodedPreferences> {
    let store = Arc::clone(&state.store);
    let error = match tokio::task::spawn_blocking(move || read_preferences(&store)).await {
        Ok(Ok(decoded)) => {
            return Some(decoded.unwrap_or_else(|| DecodedPreferences {
                preferences: AppPreferences::default(),
                unreadable_fields: Vec::new(),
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
        return false;
    };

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
/// Must run on [`LaneKey::Preferences`], which keeps other writers out between the read and
/// the write.
pub(super) async fn edit_stored_preferences(
    state: &Arc<EngineState>,
    edit: impl FnOnce(&mut AppPreferences),
) {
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
        return;
    };
    state.drop_withdrawn_grants(&mut preferences);
    edit(&mut preferences);
    if !handle_save_preferences(state, preferences).await {
        state.show_last_known_preferences();
    }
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
        state.drop_withdrawn_grants(&mut preferences);
        state.emit(CoreEvent::PreferencesLoaded { preferences });
    }
}

/// Returns `true` once the stored preferences are loaded, retrying a load that failed at
/// startup.
pub(super) async fn ensure_preferences_loaded(state: &Arc<EngineState>) -> bool {
    state.preferences_loaded.load(Ordering::SeqCst) || load_preferences(state).await
}

impl EngineState {
    /// Withdraws the saved "Always allow" grants selected by `is_withdrawn` from memory.
    /// Returns whether there were any.
    pub(super) fn forget_saved_grants(&self, is_withdrawn: impl Fn(&str) -> bool) -> bool {
        if let Ok(mut cached) = self.preferences.lock() {
            cached.always_allow_tools.retain(|key| !is_withdrawn(key));
        }
        self.saved_always_allow.lock().is_ok_and(|mut saved| {
            let before = saved.len();
            saved.retain(|key| !is_withdrawn(key));
            saved.len() != before
        })
    }

    /// Removes the grants from a stored row that were withdrawn since it was written. The row
    /// still lists them when saving the withdrawal failed.
    pub(super) fn drop_withdrawn_grants(&self, preferences: &mut AppPreferences) {
        // Before the load nothing is known about the saved grants.
        if !self.preferences_loaded.load(Ordering::SeqCst) {
            return;
        }
        if let Ok(saved) = self.saved_always_allow.lock() {
            preferences
                .always_allow_tools
                .retain(|key| saved.contains(key));
        }
    }

    /// Reports a withdrawn grant whose removal did not reach the disk, and shows every window which grants
    /// are left, so that none of them saves the withdrawn ones again.
    pub(super) fn report_unsaved_withdrawal(&self, err: impl std::fmt::Display) {
        self.report_persistence_error("Failed to persist always-allow removal", err);
        self.show_last_known_preferences();
    }

    /// Sends every window the preferences as they were last read or saved, so that none keeps
    /// showing a change that was not saved. Before the load there is nothing to show.
    fn show_last_known_preferences(&self) {
        if self.preferences_loaded.load(Ordering::SeqCst) {
            self.emit(CoreEvent::PreferencesLoaded {
                preferences: self.current_preferences(),
            });
        }
    }
}
