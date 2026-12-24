//! Application settings key/value persistence (non-secret preferences).

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::db::Store;
use crate::error::StoreResult;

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

    /// Serializes and writes a JSON setting.
    pub fn set_setting_json<T: Serialize>(&self, key: &str, value: &T) -> StoreResult<()> {
        self.set_setting(key, &serde_json::to_string(value)?)
    }
}
