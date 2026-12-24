//! Assistant preset CRUD.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use shale_core::{AssistantPreset, PresetId};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::{get_setting_tx, next_sort, parse_json, set_setting_tx};

pub(crate) fn upsert_preset_tx(
    conn: &Connection,
    preset: &AssistantPreset,
    sort_order: i64,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO presets (id, name, hotkey_slot, sort_order, data_json)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
             name = excluded.name, hotkey_slot = excluded.hotkey_slot, data_json = excluded.data_json",
        params![
            preset.id.to_string(),
            preset.name,
            preset.hotkey_slot,
            sort_order,
            serde_json::to_string(preset)?
        ],
    )?;
    Ok(())
}

pub(super) fn find_preset(conn: &Connection, id: PresetId) -> StoreResult<Option<AssistantPreset>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT data_json FROM presets WHERE id = ?1",
            params![id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|json| parse_json("preset", &json)).transpose()
}

/// Clears `slot` from every preset except `keeper`.
///
/// Reads the stored rows, so only the slot of the other preset changes, whatever version of it
/// the window that asked for the save was showing.
fn release_hotkey_slot_tx(conn: &Connection, slot: u8, keeper: PresetId) -> StoreResult<()> {
    let holders = conn
        .prepare("SELECT data_json FROM presets WHERE hotkey_slot = ?1 AND id <> ?2")?
        .query_map(params![slot, keeper.to_string()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for json in holders {
        let mut holder: AssistantPreset = parse_json("preset", &json)?;
        holder.hotkey_slot = None;
        conn.execute(
            "UPDATE presets SET hotkey_slot = NULL, data_json = ?2 WHERE id = ?1",
            params![holder.id.to_string(), serde_json::to_string(&holder)?],
        )?;
    }
    Ok(())
}

/// Setting with the servers that deleted presets were bound to, for the chats that still
/// name these presets. Nothing else of a deleted preset is kept.
pub const DELETED_SERVER_LIMITS_KEY: &str = "presets.deleted_server_limits.v1";

/// Keeps the server limit of a preset that is about to be deleted. Chats that use the preset
/// keep its prompt, so they must not get more servers either.
pub(crate) fn remember_server_limit_tx(conn: &Connection, id: PresetId) -> StoreResult<()> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT data_json FROM presets WHERE id = ?1",
            params![id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let preset: AssistantPreset = parse_json("preset", &stored)?;
    if preset.enabled_mcp_servers.is_empty() {
        return Ok(());
    }
    let mut limits = deleted_server_limits_tx(conn)?;
    limits.insert(id, preset.enabled_mcp_servers);
    set_deleted_server_limits_tx(conn, &limits)
}

/// The servers that deleted presets were bound to.
pub(crate) fn deleted_server_limits_tx(
    conn: &Connection,
) -> StoreResult<HashMap<PresetId, Vec<String>>> {
    match get_setting_tx(conn, DELETED_SERVER_LIMITS_KEY)? {
        Some(raw) => parse_json("server limits of deleted presets", &raw),
        None => Ok(HashMap::new()),
    }
}

pub(crate) fn set_deleted_server_limits_tx(
    conn: &Connection,
    limits: &HashMap<PresetId, Vec<String>>,
) -> StoreResult<()> {
    let limits = serde_json::to_string(limits)?;
    set_setting_tx(conn, DELETED_SERVER_LIMITS_KEY, &limits)
}

/// Presets.
impl Store {
    /// Lists presets in display order.
    pub fn list_presets(&self) -> StoreResult<Vec<AssistantPreset>> {
        self.with_read_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT data_json FROM presets ORDER BY sort_order, name, id")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.iter().map(|j| parse_json("preset", j)).collect()
        })
    }

    /// Loads one preset.
    pub fn get_preset(&self, id: PresetId) -> StoreResult<AssistantPreset> {
        self.with_read_conn(|conn| find_preset(conn, id))?
            .ok_or_else(|| StoreError::not_found("preset", id))
    }

    /// Inserts or updates a preset (new presets are appended to the end).
    ///
    /// A hotkey slot belongs to one preset, so saving a preset on a taken slot moves the slot.
    pub fn upsert_preset(&self, preset: &AssistantPreset) -> StoreResult<()> {
        self.with_tx(|tx| {
            if let Some(slot) = preset.hotkey_slot {
                release_hotkey_slot_tx(tx, slot, preset.id)?;
            }
            let order = next_sort(tx, "presets")?;
            upsert_preset_tx(tx, preset, order)
        })
    }

    /// Deletes a preset. Returns `false` if absent.
    pub fn delete_preset(&self, id: PresetId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM presets WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}
