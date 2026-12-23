//! Local bookkeeping: this device's identity, per-device cursors, and the last
//! synced version of every record. It lives in the same database as the data it
//! describes, so both always commit, roll back and get restored together.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::records::{RecordKey, RecordKind};
use crate::error::StoreResult;

/// Highest change timestamp known per device. Everything at or below it has
/// been taken into account.
pub(crate) type SeenClock = BTreeMap<String, i64>;

/// This device's sync setup. Absent while sync is off.
#[derive(Debug, Clone)]
pub(crate) struct SyncProfile {
    pub(crate) folder: String,
    pub(crate) vault_id: String,
    pub(crate) device_id: String,
    /// Number of the next segment this device writes.
    pub(crate) next_seq: i64,
    /// Highest hybrid logical timestamp issued or received.
    pub(crate) last_hlc: i64,
    /// Set until the first full capture after joining an existing vault.
    pub(crate) joining: bool,
    pub(crate) last_synced_at: Option<i64>,
}

/// Version of a record: a hybrid logical timestamp plus the authoring device.
/// The derived order (time first, device id as tie breaker) picks the winner of
/// concurrent edits identically on every device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version {
    pub(crate) hlc: i64,
    pub(crate) device_id: String,
}

/// Last synced state of a record.
#[derive(Debug, Clone)]
pub(crate) struct Shadow {
    pub(crate) hash: String,
    pub(crate) version: Version,
    pub(crate) deleted: bool,
}

/// One change to one record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChangeOp {
    pub(crate) kind: RecordKind,
    pub(crate) id: String,
    pub(crate) hlc: i64,
    #[serde(default)]
    pub(crate) deleted: bool,
    #[serde(default)]
    pub(crate) payload: Value,
}

/// One append-only file of the change log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Segment {
    pub(crate) version: u32,
    pub(crate) device_id: String,
    pub(crate) seq: i64,
    /// What the author had already applied from other devices. Receivers wait
    /// until they have caught up to it, so causes always precede effects.
    pub(crate) seen: SeenClock,
    pub(crate) ops: Vec<ChangeOp>,
}

pub(crate) fn load_profile(conn: &Connection) -> StoreResult<Option<SyncProfile>> {
    Ok(conn
        .query_row(
            "SELECT folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at
             FROM sync_profile",
            [],
            |r| {
                Ok(SyncProfile {
                    folder: r.get(0)?,
                    vault_id: r.get(1)?,
                    device_id: r.get(2)?,
                    next_seq: r.get(3)?,
                    last_hlc: r.get(4)?,
                    joining: r.get(5)?,
                    last_synced_at: r.get(6)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn save_profile(conn: &Connection, p: &SyncProfile) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO sync_profile
             (id, folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             folder = excluded.folder, vault_id = excluded.vault_id,
             device_id = excluded.device_id, next_seq = excluded.next_seq,
             last_hlc = excluded.last_hlc, joining = excluded.joining,
             last_synced_at = excluded.last_synced_at",
        params![
            p.folder,
            p.vault_id,
            p.device_id,
            p.next_seq,
            p.last_hlc,
            p.joining,
            p.last_synced_at
        ],
    )?;
    Ok(())
}

/// Forgets everything except recorded conflict losers.
pub(crate) fn clear_state(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "DELETE FROM sync_profile;
         DELETE FROM sync_devices;
         DELETE FROM sync_records;
         DELETE FROM sync_outbox;",
    )?;
    Ok(())
}

const SHADOW_COLUMNS: &str = "hash, hlc, device_id, deleted";

fn read_shadow(r: &Row<'_>, at: usize) -> rusqlite::Result<Shadow> {
    Ok(Shadow {
        hash: r.get(at)?,
        version: Version {
            hlc: r.get(at + 1)?,
            device_id: r.get(at + 2)?,
        },
        deleted: r.get(at + 3)?,
    })
}

pub(crate) fn get_shadow(conn: &Connection, key: &RecordKey) -> StoreResult<Option<Shadow>> {
    let sql = format!("SELECT {SHADOW_COLUMNS} FROM sync_records WHERE kind = ?1 AND id = ?2");
    Ok(conn
        .prepare_cached(&sql)?
        .query_row(params![key.kind.as_str(), key.id], |r| read_shadow(r, 0))
        .optional()?)
}

pub(crate) fn all_shadows(
    conn: &Connection,
) -> StoreResult<std::collections::HashMap<RecordKey, Shadow>> {
    let sql = format!("SELECT kind, id, {SHADOW_COLUMNS} FROM sync_records");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let mut out = std::collections::HashMap::new();
    while let Some(r) = rows.next()? {
        let kind = RecordKind::parse(&r.get::<_, String>(0)?)?;
        out.insert(
            RecordKey::new(kind, r.get::<_, String>(1)?),
            read_shadow(r, 2)?,
        );
    }
    Ok(out)
}

pub(crate) fn put_shadow(
    conn: &Connection,
    key: &RecordKey,
    conversation_id: Option<&str>,
    shadow: &Shadow,
) -> StoreResult<()> {
    conn.prepare_cached(
        "INSERT INTO sync_records (kind, id, conversation_id, hash, hlc, device_id, deleted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(kind, id) DO UPDATE SET
             hash = excluded.hash, hlc = excluded.hlc,
             device_id = excluded.device_id, deleted = excluded.deleted",
    )?
    .execute(params![
        key.kind.as_str(),
        key.id,
        conversation_id,
        shadow.hash,
        shadow.version.hlc,
        shadow.version.device_id,
        shadow.deleted
    ])?;
    Ok(())
}

/// Versions of every synced message and field of a conversation.
pub(crate) fn conversation_shadows(
    conn: &Connection,
    conversation_id: &str,
) -> StoreResult<Vec<Shadow>> {
    let sql = format!("SELECT {SHADOW_COLUMNS} FROM sync_records WHERE conversation_id = ?1");
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(params![conversation_id], |r| read_shadow(r, 0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn forget_conversation_children(
    conn: &Connection,
    conversation_id: &str,
) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_records WHERE conversation_id = ?1",
        params![conversation_id],
    )?;
    Ok(())
}

/// Drops recorded conflict values of a deleted conversation, so that deleting a
/// chat leaves none of its text behind.
pub(crate) fn forget_conversation_conflicts(
    conn: &Connection,
    conversation_id: &str,
) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_conflicts
         WHERE record_id = ?1
            OR (kind = 'message' AND json_extract(payload_json, '$.conversation_id') = ?1)",
        params![conversation_id],
    )?;
    Ok(())
}

/// Returns `(last applied segment, last applied timestamp)` for a device.
pub(crate) fn device_cursor(conn: &Connection, device_id: &str) -> StoreResult<(i64, i64)> {
    Ok(conn
        .query_row(
            "SELECT applied_seq, applied_hlc FROM sync_devices WHERE device_id = ?1",
            params![device_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0)))
}

pub(crate) fn set_device_cursor(
    conn: &Connection,
    device_id: &str,
    seq: i64,
    hlc: i64,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO sync_devices (device_id, applied_seq, applied_hlc) VALUES (?1, ?2, ?3)
         ON CONFLICT(device_id) DO UPDATE SET
             applied_seq = excluded.applied_seq, applied_hlc = excluded.applied_hlc",
        params![device_id, seq, hlc],
    )?;
    Ok(())
}

pub(crate) fn seen_clock(conn: &Connection) -> StoreResult<SeenClock> {
    let mut stmt =
        conn.prepare("SELECT device_id, applied_hlc FROM sync_devices WHERE applied_hlc > 0")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn pending_segments(conn: &Connection) -> StoreResult<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT seq FROM sync_outbox ORDER BY seq")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Gives this device a new identity after its log was continued by someone
/// else, which happens when the database was restored from a backup or copied
/// to another machine.
///
/// The old identity becomes a peer whose unknown changes are pulled like any
/// other, and local changes that never reached the target are captured again.
pub(crate) fn fork_identity(conn: &Connection, profile: &mut SyncProfile) -> StoreResult<()> {
    let old = std::mem::replace(&mut profile.device_id, uuid::Uuid::new_v4().to_string());
    let unsent: Option<(i64, i64)> = conn
        .query_row(
            "SELECT seq, first_hlc FROM sync_outbox ORDER BY seq LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let last_sent_seq = unsent.map_or(profile.next_seq, |(seq, _)| seq) - 1;
    if let Some((_, first_hlc)) = unsent {
        // An empty hash matches nothing, so the next capture resends these.
        // Tombstones are marked live for the same reason: their row is still
        // missing, which reads as a fresh deletion.
        conn.execute(
            "UPDATE sync_records SET hash = '', deleted = 0 WHERE device_id = ?1 AND hlc >= ?2",
            params![old, first_hlc],
        )?;
    }
    let last_sent_hlc: i64 = conn.query_row(
        "SELECT COALESCE(MAX(hlc), 0) FROM sync_records WHERE device_id = ?1 AND hlc < ?2",
        params![old, unsent.map_or(i64::MAX, |(_, first_hlc)| first_hlc)],
        |r| r.get(0),
    )?;
    conn.execute("DELETE FROM sync_outbox", [])?;
    set_device_cursor(conn, &old, last_sent_seq, last_sent_hlc)?;
    profile.next_seq = 1;
    save_profile(conn, profile)
}
