//! Local bookkeeping: this device's identity, the last synced version of every
//! record, and the outbox. It lives in the same database as the data it
//! describes, so both always commit, roll back and get restored together.

use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::log::{Restored, newest_file};
use super::records::{RecordKey, RecordKind};
use crate::error::StoreResult;
use crate::repo;

/// `app_settings` key persisting unresolved synced folder `parent_id` links across
/// sync segments and application restarts.
pub(crate) const DEFERRED_FOLDER_PARENTS_SETTING_KEY: &str = "sync.deferred_folder_parents.v1";

/// Upper bound on persisted unresolved folder parent links so a damaged or hostile
/// sync vault cannot grow `app_settings` without bound.
const MAX_DEFERRED_FOLDER_PARENTS: usize = 1024;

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
    /// Set until the first full capture after joining an existing vault or
    /// restoring a backup. What is captured until then counts as old.
    pub(crate) joining: bool,
    /// Set after that until everything on the target has been read once. Only
    /// then is it known which local values the log does not contain.
    pub(crate) rereading: bool,
    /// Where a restored database comes from, while it is `joining`.
    pub(crate) restored_from: Option<Restored>,
    pub(crate) last_synced_at: Option<i64>,
    /// [`crate::Store::file_identity`] of the database that owns `device_id`.
    pub(crate) database_file: Option<String>,
}

/// Version of a record: a hybrid logical timestamp plus the file that holds the
/// change. The derived order (time first, file id as tie breaker) picks the
/// winner of concurrent edits identically on every device.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct Version {
    pub(crate) hlc: i64,
    pub(crate) file_id: String,
}

/// A synced folder whose `parent_id` was absent when written and is waiting for
/// that parent folder to arrive in a later segment or record-completion batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeferredFolderParent {
    pub(crate) parent_id: String,
    pub(crate) version: Version,
    pub(crate) payload_hash: String,
}

/// Transactional handle for persisted deferred folder parent links in `app_settings`.
///
/// Only writes to SQLite when the pending set actually changed (or an unreadable/empty
/// entry needs cleanup), avoiding unnecessary writes on ordinary sync segments.
#[derive(Debug, Clone)]
pub(crate) struct DeferredFolderParents {
    entries: BTreeMap<String, DeferredFolderParent>,
    initial: BTreeMap<String, DeferredFolderParent>,
    dirty: bool,
}

impl DeferredFolderParents {
    pub(crate) fn load(conn: &Connection) -> StoreResult<Self> {
        let Some(raw) = repo::get_setting_tx(conn, DEFERRED_FOLDER_PARENTS_SETTING_KEY)? else {
            return Ok(Self {
                entries: BTreeMap::new(),
                initial: BTreeMap::new(),
                dirty: false,
            });
        };
        let Ok(mut entries) = serde_json::from_str::<BTreeMap<String, DeferredFolderParent>>(&raw)
        else {
            tracing::warn!(
                key = DEFERRED_FOLDER_PARENTS_SETTING_KEY,
                "ignoring unreadable deferred sync folder parent state"
            );
            return Ok(Self {
                entries: BTreeMap::new(),
                initial: BTreeMap::new(),
                dirty: true,
            });
        };
        let raw_len = entries.len();
        entries.retain(|folder_id, entry| {
            repo::parse_id::<shale_core::FolderId>("folder id", folder_id).is_ok()
                && repo::parse_id::<shale_core::FolderId>("folder parent", &entry.parent_id).is_ok()
                && folder_id != &entry.parent_id
                && !entry.version.file_id.is_empty()
                && !entry.payload_hash.is_empty()
        });
        let dirty = entries.len() != raw_len || entries.is_empty();
        let initial = entries.clone();
        Ok(Self {
            entries,
            initial,
            dirty,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn get(&self, folder_id: &str) -> Option<&DeferredFolderParent> {
        self.entries.get(folder_id)
    }

    pub(crate) fn insert(&mut self, folder_id: String, entry: DeferredFolderParent) {
        self.entries.insert(folder_id, entry);
    }

    pub(crate) fn remove(&mut self, folder_id: &str) {
        self.entries.remove(folder_id);
    }

    pub(crate) fn pairs(&self) -> Vec<(String, Option<String>)> {
        self.entries
            .iter()
            .map(|(id, entry)| (id.clone(), Some(entry.parent_id.clone())))
            .collect()
    }

    pub(crate) fn save(mut self, conn: &Connection) -> StoreResult<()> {
        if self.entries.len() > MAX_DEFERRED_FOLDER_PARENTS {
            let overflow = self.entries.len() - MAX_DEFERRED_FOLDER_PARENTS;
            let mut by_age: Vec<(Version, String)> = self
                .entries
                .iter()
                .map(|(folder_id, entry)| (entry.version.clone(), folder_id.clone()))
                .collect();
            by_age.sort();
            for (_, folder_id) in by_age.into_iter().take(overflow) {
                self.entries.remove(&folder_id);
            }
            tracing::warn!(
                dropped = overflow,
                limit = MAX_DEFERRED_FOLDER_PARENTS,
                "evicted oldest deferred sync folder parent links to stay within bound"
            );
        }
        if !self.dirty && self.entries == self.initial {
            return Ok(());
        }
        if self.entries.is_empty() {
            clear_deferred_folder_parents(conn)
        } else {
            repo::set_setting_tx(
                conn,
                DEFERRED_FOLDER_PARENTS_SETTING_KEY,
                &serde_json::to_string(&self.entries)?,
            )
        }
    }
}

pub(crate) fn clear_deferred_folder_parents(conn: &Connection) -> StoreResult<()> {
    repo::delete_setting_tx(conn, DEFERRED_FOLDER_PARENTS_SETTING_KEY)?;
    Ok(())
}

pub(crate) fn remove_deferred_folder_parent(conn: &Connection, folder_id: &str) -> StoreResult<()> {
    let mut deferred = DeferredFolderParents::load(conn)?;
    deferred.remove(folder_id);
    deferred.save(conn)
}

/// Last synced state of a record: its winning change.
#[derive(Debug, Clone)]
pub(crate) struct Shadow {
    pub(crate) hash: String,
    pub(crate) version: Version,
    /// There is no local row, because the record was deleted or its content is
    /// still being fetched.
    pub(crate) absent: bool,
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

pub(crate) fn load_profile(conn: &Connection) -> StoreResult<Option<SyncProfile>> {
    let row = conn
        .query_row(
            "SELECT folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at,
                    database_file, rereading, restored_from
             FROM sync_profile",
            [],
            |r| {
                let restored_from: Option<String> = r.get(9)?;
                let profile = SyncProfile {
                    folder: r.get(0)?,
                    vault_id: r.get(1)?,
                    device_id: r.get(2)?,
                    next_seq: r.get(3)?,
                    last_hlc: r.get(4)?,
                    joining: r.get(5)?,
                    last_synced_at: r.get(6)?,
                    database_file: r.get(7)?,
                    rereading: r.get(8)?,
                    restored_from: None,
                };
                Ok((profile, restored_from))
            },
        )
        .optional()?;
    let Some((mut profile, restored_from)) = row else {
        return Ok(None);
    };
    profile.restored_from = restored_from
        .map(|raw| repo::parse_json("sync profile", &raw))
        .transpose()?;
    Ok(Some(profile))
}

pub(crate) fn save_profile(conn: &Connection, p: &SyncProfile) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO sync_profile
             (id, folder, vault_id, device_id, next_seq, last_hlc, joining, last_synced_at,
              database_file, rereading, restored_from)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
             folder = excluded.folder, vault_id = excluded.vault_id,
             device_id = excluded.device_id, next_seq = excluded.next_seq,
             last_hlc = excluded.last_hlc, joining = excluded.joining,
             last_synced_at = excluded.last_synced_at,
             database_file = excluded.database_file,
             rereading = excluded.rereading,
             restored_from = excluded.restored_from",
        params![
            p.folder,
            p.vault_id,
            p.device_id,
            p.next_seq,
            p.last_hlc,
            p.joining,
            p.last_synced_at,
            p.database_file,
            p.rereading,
            p.restored_from
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?
        ],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO sync_own_ids (device_id) VALUES (?1)",
        params![p.device_id],
    )?;
    Ok(())
}

/// Whether this database wrote a file, under its present or a former id.
pub(crate) fn is_own_file(conn: &Connection, file_id: &str) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_files JOIN sync_own_ids USING (device_id)
                       WHERE file_id = ?1)",
        params![file_id],
        |r| r.get(0),
    )?)
}

/// Forgets everything except recorded conflict losers and the ids this
/// database has used, which tell which of those losers were written here.
pub(crate) fn clear_state(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "DELETE FROM sync_profile;
         DELETE FROM sync_files;
         DELETE FROM sync_chains;
         DELETE FROM sync_missing;
         DELETE FROM sync_deletions;
         DELETE FROM sync_incomplete;
         DELETE FROM sync_backup;
         DELETE FROM sync_history;
         DELETE FROM sync_records;
         DELETE FROM sync_outbox;",
    )?;
    clear_deferred_folder_parents(conn)?;
    Ok(())
}

const SHADOW_COLUMNS: &str = "hash, hlc, file_id, absent";

fn read_shadow(r: &Row<'_>, at: usize) -> rusqlite::Result<Shadow> {
    Ok(Shadow {
        hash: r.get(at)?,
        version: Version {
            hlc: r.get(at + 1)?,
            file_id: r.get(at + 2)?,
        },
        absent: r.get(at + 3)?,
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
        "INSERT INTO sync_records (kind, id, conversation_id, hash, hlc, file_id, absent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(kind, id) DO UPDATE SET
             hash = excluded.hash, hlc = excluded.hlc,
             file_id = excluded.file_id, absent = excluded.absent",
    )?
    .execute(params![
        key.kind.as_str(),
        key.id,
        conversation_id,
        shadow.hash,
        shadow.version.hlc,
        shadow.version.file_id,
        shadow.absent
    ])?;
    Ok(())
}

/// Synced state of a conversation itself and of its fields and messages.
pub(crate) fn conversation_shadows(
    conn: &Connection,
    conversation_id: &str,
) -> StoreResult<Vec<(RecordKey, Shadow)>> {
    let sql = format!(
        "SELECT kind, id, {SHADOW_COLUMNS} FROM sync_records WHERE kind = ?2 AND id = ?1
         UNION ALL
         SELECT kind, id, {SHADOW_COLUMNS} FROM sync_records WHERE conversation_id = ?1"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params![conversation_id, RecordKind::Conversation.as_str()])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let kind = RecordKind::parse(&r.get::<_, String>(0)?)?;
        out.push((
            RecordKey::new(kind, r.get::<_, String>(1)?),
            read_shadow(r, 2)?,
        ));
    }
    Ok(out)
}

/// Notes that nothing of a conversation is stored here any more. Its versions
/// stay, because they tell which file holds what if it has to come back.
pub(crate) fn mark_conversation_absent(
    conn: &Connection,
    conversation_id: &str,
) -> StoreResult<()> {
    conn.execute(
        "UPDATE sync_records SET absent = 1
         WHERE conversation_id = ?1 OR (kind = ?2 AND id = ?1)",
        params![conversation_id, RecordKind::Conversation.as_str()],
    )?;
    conn.execute(
        "DELETE FROM sync_incomplete WHERE conversation_id = ?1",
        params![conversation_id],
    )?;
    Ok(())
}

/// Whether the log holds content of a conversation that is not stored here.
pub(crate) fn lacks_content(conn: &Connection, conversation_id: &str) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_records
                       WHERE conversation_id = ?1 AND absent = 1)
             OR EXISTS(SELECT 1 FROM sync_records
                       WHERE kind = ?2 AND id = ?1 AND absent = 1)",
        params![conversation_id, RecordKind::Conversation.as_str()],
        |r| r.get(0),
    )?)
}

/// Conversations that lack content which the log contains.
pub(crate) fn incomplete_conversations(conn: &Connection) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare("SELECT conversation_id FROM sync_incomplete")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Ids of all files that were written or applied here.
pub(crate) fn applied_files(conn: &Connection) -> StoreResult<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT file_id FROM sync_files")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A sealed file that was not uploaded yet.
#[derive(Debug, Clone)]
pub(crate) struct OutboxFile {
    pub(crate) device_id: String,
    pub(crate) seq: i64,
    pub(crate) file_id: String,
    pub(crate) changes: u32,
}

pub(crate) fn pending_files(conn: &Connection) -> StoreResult<Vec<OutboxFile>> {
    let mut stmt = conn.prepare(
        "SELECT device_id, seq, file_id, changes FROM sync_outbox JOIN sync_files USING (file_id)
         ORDER BY position",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(OutboxFile {
            device_id: r.get(0)?,
            seq: r.get(1)?,
            file_id: r.get(2)?,
            changes: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn sealed_file(conn: &Connection, file_id: &str) -> StoreResult<Option<Vec<u8>>> {
    Ok(conn
        .query_row(
            "SELECT sealed FROM sync_outbox WHERE file_id = ?1",
            params![file_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn mark_sent(conn: &Connection, file_id: &str) -> StoreResult<()> {
    conn.execute(
        "DELETE FROM sync_outbox WHERE file_id = ?1",
        params![file_id],
    )?;
    Ok(())
}

/// Newest file under `own_id` that was uploaded.
pub(crate) fn newest_sent_file(
    conn: &Connection,
    own_id: &str,
) -> StoreResult<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            "SELECT seq, file_id FROM sync_files
             WHERE device_id = ?1 AND file_id NOT IN (SELECT file_id FROM sync_outbox)
             ORDER BY seq DESC LIMIT 1",
            params![own_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Gives this device a new identity because its database was restored from a
/// backup or copied, so another copy may have continued, or may still
/// continue, the log under the old one. That log is then followed like any
/// other.
///
/// Whatever was not sent yet is dated right after the last change this database
/// knew (`joining`), because nobody can tell when a value was edited. It loses
/// against everything that the other copy wrote after the backup.
///
/// `backup` lists what the database held when it was opened for the first time
/// after the restore. It is `None` if the restore was noticed only later.
/// Without it, nothing counts as known to the computer that made the backup.
pub(crate) fn begin_new_log(
    conn: &Connection,
    profile: &mut SyncProfile,
    database_file: Option<String>,
    backup: Option<Vec<(RecordKey, String)>>,
) -> StoreResult<()> {
    let old = std::mem::replace(&mut profile.device_id, uuid::Uuid::new_v4().to_string());
    // A copy of a restored database that has not sent anything still goes back
    // to the same backup.
    if !profile.joining || profile.restored_from.is_none() {
        conn.execute("DELETE FROM sync_backup", [])?;
        for (key, hash) in backup.into_iter().flatten() {
            conn.execute(
                "INSERT INTO sync_backup (kind, id, hash) VALUES (?1, ?2, ?3)",
                params![key.kind.as_str(), key.id, hash],
            )?;
        }
        profile.restored_from = Some(Restored {
            after: newest_file(conn, &old)?.map(|file| file.file_id),
            device: old,
        });
    }
    if profile.joining && profile.last_hlc < 0 {
        profile.last_hlc = joining_time();
    }
    profile.next_seq = 1;
    profile.joining = true;
    profile.rereading = true;
    profile.database_file = database_file;
    save_profile(conn, profile)
}

/// Fetches everything from the log again that is synced but has no row here.
///
/// In a database that was restored, copied or rescued, a missing row may be the
/// result of damage. It must never be sent as a deletion, because that would
/// remove the good copies on all other devices. A deletion that the user made
/// but that was not sent before the copy was made is given up with it.
pub(crate) fn refetch_lost_rows(conn: &Connection) -> StoreResult<()> {
    const LOST: &str = "absent = 0 AND (
        (kind = 'conversation' AND id NOT IN (SELECT id FROM conversations))
        OR conversation_id NOT IN (SELECT id FROM conversations)
        OR (kind = 'message' AND id NOT IN (SELECT id FROM messages))
        OR (kind = 'preset' AND id NOT IN (SELECT id FROM presets))
        OR (kind = 'folder' AND id NOT IN (SELECT id FROM folders))
        OR (kind = 'prompt_template' AND id NOT IN (SELECT id FROM prompt_templates)))";
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO sync_incomplete (conversation_id)
             SELECT COALESCE(conversation_id, id) FROM sync_records
             WHERE (kind = 'conversation' OR conversation_id IS NOT NULL) AND {LOST}"
        ),
        [],
    )?;
    conn.execute(
        &format!("UPDATE sync_records SET absent = 1 WHERE {LOST}"),
        [],
    )?;
    Ok(())
}

/// Folders, presets and prompts that are synced but not stored here.
pub(crate) fn absent_records(conn: &Connection) -> StoreResult<Vec<(RecordKey, Version)>> {
    let mut stmt = conn.prepare(
        "SELECT kind, id, hlc, file_id FROM sync_records
         WHERE kind IN ('folder', 'preset', 'prompt_template') AND absent = 1",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let kind = RecordKind::parse(&r.get::<_, String>(0)?)?;
        let version = Version {
            hlc: r.get(2)?,
            file_id: r.get(3)?,
        };
        out.push((RecordKey::new(kind, r.get::<_, String>(1)?), version));
    }
    Ok(out)
}

/// Where the timestamps of a device that joins an existing vault start. They are
/// negative, so that everything in the vault counts as later, and the later a
/// device joins, the earlier they are. A device that joins once more therefore
/// never puts its copy of old content above the one it sent before.
pub(crate) fn joining_time() -> i64 {
    -(chrono::Utc::now().timestamp_millis() << 16)
}

/// Whether a value was in the backup that this database was restored from.
pub(crate) fn is_in_backup(conn: &Connection, key: &RecordKey, hash: &str) -> StoreResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_backup WHERE kind = ?1 AND id = ?2 AND hash = ?3)",
        params![key.kind.as_str(), key.id, hash],
        |r| r.get(0),
    )?)
}

pub(crate) fn has_backup_content(conn: &Connection) -> StoreResult<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM sync_backup)", [], |r| r.get(0))?)
}
