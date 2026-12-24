//! Application settings key/value persistence (non-secret preferences).

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use shale_core::AppPreferences;

use crate::db::Store;
use crate::error::StoreResult;
use crate::sync::{
    PREFERENCES_SETTING_KEY, UNREADABLE_PREFERENCES_BACKUP_KEY, accept_reset_preferences,
};

use super::parse_json;

pub(crate) fn get_setting_tx(conn: &Connection, key: &str) -> StoreResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn set_setting_tx(conn: &Connection, key: &str, value: &str) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn delete_setting_tx(conn: &Connection, key: &str) -> StoreResult<bool> {
    Ok(conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])? > 0)
}

/// Like [`Store::update_preferences`], within a transaction.
///
/// If a part of the stored preferences cannot be read, the row is first copied to
/// [`UNREADABLE_PREFERENCES_BACKUP_KEY`]. When that fails, nothing is replaced.
fn update_preferences_tx(
    conn: &Connection,
    change: impl FnOnce(&mut AppPreferences) -> StoreResult<()>,
) -> StoreResult<AppPreferences> {
    let raw = get_setting_tx(conn, PREFERENCES_SETTING_KEY)?;
    let (mut preferences, unreadable) = match raw.as_deref().map(AppPreferences::decode_stored) {
        Some(decoded) => (decoded.preferences, decoded.unreadable_fields),
        None => (AppPreferences::for_new_profile(), Vec::new()),
    };
    let before = preferences.clone();
    change(&mut preferences)?;
    preferences.sanitize();
    let updated = serde_json::to_string(&preferences)?;
    if raw.as_ref() != Some(&updated) {
        if let Some(raw) = raw.as_ref().filter(|_| !unreadable.is_empty()) {
            set_setting_tx(conn, UNREADABLE_PREFERENCES_BACKUP_KEY, raw)?;
            accept_reset_preferences(conn, &unreadable, &before, &preferences)?;
        }
        set_setting_tx(conn, PREFERENCES_SETTING_KEY, &updated)?;
    }
    Ok(preferences)
}

/// Application settings (small key/value pairs; never put secrets here).
impl Store {
    /// Reads a setting.
    pub fn get_setting(&self, key: &str) -> StoreResult<Option<String>> {
        self.with_read_conn(|conn| get_setting_tx(conn, key))
    }

    /// Writes a setting.
    pub fn set_setting(&self, key: &str, value: &str) -> StoreResult<()> {
        self.with_conn(|conn| set_setting_tx(conn, key, value))
    }

    /// Removes a setting. Returns `false` if absent.
    pub fn delete_setting(&self, key: &str) -> StoreResult<bool> {
        self.with_conn(|conn| delete_setting_tx(conn, key))
    }

    /// Reads and deserializes a JSON setting.
    pub fn get_setting_json<T: DeserializeOwned>(&self, key: &str) -> StoreResult<Option<T>> {
        self.get_setting(key)?
            .map(|s| parse_json("setting", &s))
            .transpose()
    }

    /// Changes the stored preferences and returns them.
    ///
    /// Reading and writing share one transaction, because sync writes
    /// preferences too and its values must not be replaced by older ones.
    pub fn update_preferences(
        &self,
        change: impl FnOnce(&mut AppPreferences) -> StoreResult<()>,
    ) -> StoreResult<AppPreferences> {
        self.with_tx(|tx| update_preferences_tx(tx, change))
    }

    /// Serializes and writes a JSON setting.
    pub fn set_setting_json<T: Serialize>(&self, key: &str, value: &T) -> StoreResult<()> {
        self.set_setting(key, &serde_json::to_string(value)?)
    }
}
