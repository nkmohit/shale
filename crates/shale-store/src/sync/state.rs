//! Local bookkeeping: this device's identity, per-device cursors, and the last
//! synced version of every record. It lives in the same database as the data it
//! describes, so both always commit, roll back and get restored together.

use std::collections::{BTreeMap, BTreeSet};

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
    /// [`crate::Store::file_identity`] of the database that owns `device_id`.
    pub(crate) database_file: Option<String>,
}

/// A change file that was sent by this device or applied from another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownSegment {
    pub(crate) seq: i64,
    /// Identifies the exact file, not just its number. See
    /// [`super::vault::blob_id`].
    pub(crate) file_id: String,
    pub(crate) last_hlc: i64,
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
    /// File id of the author's segment before this one, `None` for the first.
    pub(crate) previous: Option<String>,
    /// File id of this segment. It exists only once the segment is sealed.
    #[serde(skip)]
    pub(crate) file_id: String,
    /// What the author had already applied from other devices. Receivers wait
    /// until they have caught up to it, so causes always precede effects.
    pub(crate) seen: SeenClock,
    pub(crate) ops: Vec<ChangeOp>,
}

pub(crate) fn load_profile(conn: &Connection) -> StoreResult<Option<SyncProfile>> {
    Ok(conn
        .query_row(
            "SELECT folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at,
                    database_file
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
                    database_file: r.get(7)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn save_profile(conn: &Connection, p: &SyncProfile) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO sync_profile
             (id, folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at,
              database_file)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
             folder = excluded.folder, vault_id = excluded.vault_id,
             device_id = excluded.device_id, next_seq = excluded.next_seq,
             last_hlc = excluded.last_hlc, joining = excluded.joining,
             last_synced_at = excluded.last_synced_at,
             database_file = excluded.database_file",
        params![
            p.folder,
            p.vault_id,
            p.device_id,
            p.next_seq,
            p.last_hlc,
            p.joining,
            p.last_synced_at,
            p.database_file
        ],
    )?;
    Ok(())
}

/// Forgets everything except recorded conflict losers.
pub(crate) fn clear_state(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "DELETE FROM sync_profile;
         DELETE FROM sync_segments;
         DELETE FROM sync_waiting;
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

fn read_segment_row(r: &Row<'_>) -> rusqlite::Result<KnownSegment> {
    Ok(KnownSegment {
        seq: r.get(0)?,
        file_id: r.get(1)?,
        last_hlc: r.get(2)?,
    })
}

/// Newest known segment of a device below `before`.
pub(crate) fn segment_before(
    conn: &Connection,
    device_id: &str,
    before: i64,
) -> StoreResult<Option<KnownSegment>> {
    Ok(conn
        .prepare_cached(
            "SELECT seq, file_id, last_hlc FROM sync_segments
             WHERE device_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT 1",
        )?
        .query_row(params![device_id, before], read_segment_row)
        .optional()?)
}

/// Newest known segment of a device, which is how far its log was followed.
pub(crate) fn last_segment(
    conn: &Connection,
    device_id: &str,
) -> StoreResult<Option<KnownSegment>> {
    segment_before(conn, device_id, i64::MAX)
}

pub(crate) fn add_segment(
    conn: &Connection,
    device_id: &str,
    segment: &KnownSegment,
) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO sync_segments (device_id, seq, file_id, last_hlc) VALUES (?1, ?2, ?3, ?4)",
        params![device_id, segment.seq, segment.file_id, segment.last_hlc],
    )?;
    Ok(())
}

/// Forgets every segment of a device after `seq`, so that they are read again.
pub(crate) fn rewind_device(conn: &Connection, device_id: &str, seq: i64) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_segments WHERE device_id = ?1 AND seq > ?2",
        params![device_id, seq],
    )?;
    Ok(())
}

/// Newest known segment number of every other device.
pub(crate) fn followed_devices(
    conn: &Connection,
    own_id: &str,
) -> StoreResult<BTreeMap<String, i64>> {
    let mut stmt = conn.prepare(
        "SELECT device_id, MAX(seq) FROM sync_segments WHERE device_id != ?1 GROUP BY device_id",
    )?;
    let rows = stmt.query_map(params![own_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn seen_clock(conn: &Connection, own_id: &str) -> StoreResult<SeenClock> {
    let mut stmt = conn.prepare(
        "SELECT device_id, MAX(last_hlc) FROM sync_segments
         WHERE device_id != ?1 GROUP BY device_id",
    )?;
    let rows = stmt.query_map(params![own_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Records which devices are waiting and returns since when the first one is.
pub(crate) fn update_waiting(
    conn: &Connection,
    devices: &BTreeSet<String>,
    now: i64,
) -> StoreResult<Option<i64>> {
    let mut stmt = conn.prepare("SELECT device_id FROM sync_waiting")?;
    let known: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for device in known.iter().filter(|id| !devices.contains(*id)) {
        conn.execute(
            "DELETE FROM sync_waiting WHERE device_id = ?1",
            params![device],
        )?;
    }
    for device in devices {
        conn.execute(
            "INSERT OR IGNORE INTO sync_waiting (device_id, since) VALUES (?1, ?2)",
            params![device, now],
        )?;
    }
    Ok(conn.query_row("SELECT MIN(since) FROM sync_waiting", [], |r| r.get(0))?)
}

pub(crate) fn pending_segments(conn: &Connection) -> StoreResult<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT seq FROM sync_outbox ORDER BY seq")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// File id of the newest segment this device has written or is about to write.
pub(crate) fn newest_own_file_id(conn: &Connection, own_id: &str) -> StoreResult<Option<String>> {
    let pending: Option<String> = conn
        .query_row(
            "SELECT file_id FROM sync_outbox ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match pending {
        Some(id) => Ok(Some(id)),
        None => Ok(last_segment(conn, own_id)?.map(|segment| segment.file_id)),
    }
}

/// Moves an uploaded segment from the outbox to the known segments.
pub(crate) fn mark_sent(conn: &Connection, own_id: &str, seq: i64) -> StoreResult<()> {
    let sent = conn
        .query_row(
            "DELETE FROM sync_outbox WHERE seq = ?1 RETURNING seq, file_id, last_hlc",
            params![seq],
            read_segment_row,
        )
        .optional()?;
    match sent {
        Some(sent) => add_segment(conn, own_id, &sent),
        None => Ok(()),
    }
}

/// Gives this device a new identity because its database was restored from a
/// backup or copied, so another copy may have continued, or may still
/// continue, the log under the old one.
///
/// `last_good` is the newest segment that this database and the target agree
/// on. The old identity becomes a peer that is followed from there like any
/// other, and local changes made after it are captured again.
pub(crate) fn fork_identity(
    conn: &Connection,
    profile: &mut SyncProfile,
    last_good: Option<&KnownSegment>,
    database_file: Option<String>,
) -> StoreResult<()> {
    let old = std::mem::replace(&mut profile.device_id, uuid::Uuid::new_v4().to_string());
    let (seq, hlc) = last_good.map_or((0, 0), |segment| (segment.seq, segment.last_hlc));
    // An empty hash matches nothing, so the next capture resends these.
    // Tombstones are marked live for the same reason: their row is still
    // missing, which reads as a fresh deletion.
    conn.execute(
        "UPDATE sync_records SET hash = '', deleted = 0 WHERE device_id = ?1 AND hlc > ?2",
        params![old, hlc],
    )?;
    conn.execute("DELETE FROM sync_outbox", [])?;
    rewind_device(conn, &old, seq)?;
    profile.next_seq = 1;
    profile.database_file = database_file;
    save_profile(conn, profile)
}
