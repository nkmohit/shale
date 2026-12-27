//! Turns local edits into change-log segments.
//!
//! Changes are found by comparing the tables with the last synced state rather
//! than by hooking every write path, so nothing that edits the database can
//! forget to report itself, and nothing is recorded while sync is off.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use rusqlite::Connection;

use super::log::{Segment, add_deletion, add_file, current_causes};
use super::records::{
    CONVERSATION_FIELDS, LocalRecord, RecordKey, RecordKind, SYNCED_PREFERENCES, is_initial_value,
    limited_deleted_presets, read_local,
};
use super::state::{
    ChangeOp, Shadow, SyncProfile, Version, all_shadows, get_shadow, has_backup_content,
    is_in_backup, load_profile, mark_conversation_absent, put_shadow,
    remove_deferred_folder_parent, save_profile,
};
use super::target::segment_name;
use super::vault::{MAX_PLAINTEXT_BYTES, Vault, new_blob_id};
use super::{SEGMENT_VERSION, SyncError};
use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::repo;

/// A segment is closed once it holds this much. Keeping segments small bounds
/// memory and the time one transaction holds the write lock.
const SEGMENT_TARGET_BYTES: usize = 4 * 1024 * 1024;
const SEGMENT_MAX_OPS: usize = 1_000;

/// The first change of an ordinary segment gets a timestamp whose low bits are
/// zero. The numbers in between stay free for restored content, which must be
/// later than what the backup knew and earlier than what was written after it,
/// also if a clock was wrong.
const RESERVED_TICKS: i64 = 0xffff;

#[cfg(test)]
thread_local! {
    /// How often this thread has looked through all data for changes.
    pub(crate) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Compares a record with its synced state. This is the single definition of
/// "has an unsent local change", shared by capture and apply.
pub(crate) fn has_unsent_change(
    key: &RecordKey,
    local: Option<&LocalRecord>,
    shadow: Option<&Shadow>,
) -> StoreResult<bool> {
    Ok(match (local, shadow) {
        // While a chat is being fetched, its fields still have initial values.
        (Some(local), Some(shadow)) if shadow.absent => !is_initial_value(key, &local.payload)?,
        (Some(local), Some(shadow)) => shadow.hash != local.hash,
        (Some(local), None) => !is_initial_value(key, &local.payload)?,
        (None, Some(shadow)) => !shadow.absent && key.kind.can_be_deleted(),
        (None, None) => false,
    })
}

fn ids(conn: &Connection, sql: &str) -> StoreResult<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Lists changed records in an order in which they can be applied one by one:
/// folders before conversations, conversations before messages, parents before
/// children, deletions last.
pub(crate) fn changed_keys(conn: &Connection) -> StoreResult<Vec<RecordKey>> {
    let shadows = all_shadows(conn)?;
    let mut out = Vec::new();
    let mut visit = |key: RecordKey| -> StoreResult<()> {
        let local = read_local(conn, &key)?;
        if local.is_some() && has_unsent_change(&key, local.as_ref(), shadows.get(&key))? {
            out.push(key);
        }
        Ok(())
    };

    let templates: HashSet<String> = ids(conn, "SELECT id FROM prompt_templates")?
        .into_iter()
        .collect();
    let presets = ids(conn, "SELECT id FROM presets ORDER BY sort_order, id")?;
    let folder_rows: Vec<(String, Option<String>)> = conn
        .prepare("SELECT id, parent_id FROM folders ORDER BY sort_order, id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let folders = repo::topo_sort_folder_ids(&folder_rows);
    let conversations = ids(conn, "SELECT id FROM conversations ORDER BY created_at, id")?;

    for id in &folders {
        visit(RecordKey::new(RecordKind::Folder, id))?;
    }
    for id in &presets {
        visit(RecordKey::new(RecordKind::Preset, id))?;
    }
    for id in limited_deleted_presets(conn)? {
        visit(RecordKey::new(RecordKind::DeletedPresetServers, id))?;
    }
    for id in SYNCED_PREFERENCES {
        visit(RecordKey::new(RecordKind::Preference, id))?;
    }
    for id in &conversations {
        visit(RecordKey::new(RecordKind::Conversation, id))?;
        for field in CONVERSATION_FIELDS {
            visit(RecordKey::new(field, id))?;
        }
    }

    let gone = |kind: RecordKind, present: &HashSet<&str>| -> Vec<RecordKey> {
        let mut keys: Vec<RecordKey> = shadows
            .iter()
            .filter(|(key, shadow)| {
                key.kind == kind && !shadow.absent && !present.contains(key.id.as_str())
            })
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort();
        keys
    };
    // A deleted template goes first so that a new one can take over its command.
    let mut template_keys = gone(
        RecordKind::PromptTemplate,
        &templates.iter().map(String::as_str).collect(),
    );
    let mut sorted: Vec<&String> = templates.iter().collect();
    sorted.sort();
    for id in sorted {
        let key = RecordKey::new(RecordKind::PromptTemplate, id);
        let local = read_local(conn, &key)?;
        if has_unsent_change(&key, local.as_ref(), shadows.get(&key))? {
            template_keys.push(key);
        }
    }
    out.extend(template_keys);
    out.extend(changed_messages(conn, &shadows)?);
    for (kind, present) in [
        (RecordKind::Conversation, &conversations),
        (RecordKind::Preset, &presets),
        (RecordKind::Folder, &folders),
    ] {
        out.extend(gone(kind, &present.iter().map(String::as_str).collect()));
    }
    Ok(out)
}

fn changed_messages(
    conn: &Connection,
    shadows: &HashMap<RecordKey, Shadow>,
) -> StoreResult<Vec<RecordKey>> {
    let mut ready: Vec<RecordKey> = Vec::new();
    let mut waiting: HashMap<String, Vec<RecordKey>> = HashMap::new();
    let mut changed: HashSet<String> = HashSet::new();
    repo::for_each_message(conn, |message| {
        if message.status.is_in_progress() {
            return Ok(());
        }
        let record = LocalRecord::message(&message)?;
        let key = RecordKey::new(RecordKind::Message, message.id.to_string());
        if !has_unsent_change(&key, Some(&record), shadows.get(&key))? {
            return Ok(());
        }
        changed.insert(key.id.clone());
        match record.parent_id {
            Some(parent) => waiting.entry(parent).or_default().push(key),
            None => ready.push(key),
        }
        Ok(())
    })?;
    // Messages whose parent needs no sending can go right away.
    let unblocked: Vec<String> = waiting
        .keys()
        .filter(|parent| !changed.contains(*parent))
        .cloned()
        .collect();
    for parent in unblocked {
        ready.extend(waiting.remove(&parent).unwrap_or_default());
    }
    ready.sort();
    let mut at = 0;
    while let Some(key) = ready.get(at) {
        let children = waiting.remove(&key.id).unwrap_or_default();
        ready.extend(children);
        at += 1;
    }
    Ok(ready)
}

/// Re-reads one record inside the write transaction and records its change.
/// With `only_backup`, values that were written after a restore are left out.
fn capture_record(
    conn: &Connection,
    key: &RecordKey,
    profile: &mut SyncProfile,
    file_id: &str,
    only_backup: bool,
) -> StoreResult<Option<ChangeOp>> {
    let local = read_local(conn, key)?;
    let shadow = get_shadow(conn, key)?;
    if !has_unsent_change(key, local.as_ref(), shadow.as_ref())? {
        return Ok(None);
    }
    if only_backup
        && !local
            .as_ref()
            .map_or(Ok(false), |local| is_in_backup(conn, key, &local.hash))?
    {
        return Ok(None);
    }
    if let Some(local) = &local {
        // Receivers need the conversation and the parent message first. If one
        // is not synced yet, the next run picks this record up again.
        let mut requires = Vec::new();
        if let Some(id) = &local.conversation_id {
            requires.push(RecordKey::new(RecordKind::Conversation, id));
        }
        if let Some(id) = &local.parent_id {
            requires.push(RecordKey::new(RecordKind::Message, id));
        }
        for required in requires {
            if get_shadow(conn, &required)?.is_none_or(|s| s.absent) {
                return Ok(None);
            }
        }
    }

    profile.last_hlc = if profile.joining {
        // Data that predates joining carries no usable edit time. Dating it as
        // early as possible lets the existing vault win every disagreement.
        profile.last_hlc + 1
    } else {
        (profile.last_hlc + 1).max(Utc::now().timestamp_millis() << 16)
    };
    let version = Version {
        hlc: profile.last_hlc,
        file_id: file_id.to_owned(),
    };
    let op = |deleted, payload| ChangeOp {
        kind: key.kind,
        id: key.id.clone(),
        hlc: version.hlc,
        deleted,
        payload,
    };
    let Some(local) = local else {
        add_deletion(conn, key, &version)?;
        if key.kind == RecordKind::Conversation {
            mark_conversation_absent(conn, &key.id)?;
        } else if let Some(shadow) = shadow {
            put_shadow(
                conn,
                key,
                None,
                &Shadow {
                    absent: true,
                    ..shadow
                },
            )?;
        }
        if key.kind == RecordKind::Folder {
            remove_deferred_folder_parent(conn, &key.id)?;
        }
        return Ok(Some(op(true, serde_json::Value::Null)));
    };
    let op = op(false, local.payload);
    put_shadow(
        conn,
        key,
        local.conversation_id.as_deref(),
        &Shadow {
            hash: local.hash,
            version,
            absent: false,
        },
    )?;
    if key.kind == RecordKind::Folder {
        remove_deferred_folder_parent(conn, &key.id)?;
    }
    Ok(Some(op))
}

/// Records every unsent local change in the outbox. The outbox row and the
/// updated bookkeeping commit together, so a crash neither loses nor repeats a
/// change.
pub(crate) fn capture_changes(
    store: &Store,
    vault: &Vault,
    cancelled: &dyn Fn() -> bool,
) -> StoreResult<()> {
    // Taken before looking, so that a write in the meantime is not missed.
    let (state, nothing_new) = store.database_state()?;
    if nothing_new {
        return Ok(());
    }
    #[cfg(test)]
    SCANS.with(|scans| scans.set(scans.get() + 1));
    let keys = store.with_read_snapshot(changed_keys)?;
    if store.with_read_conn(has_backup_content)?
        && !write_segments(store, vault, &keys, true, cancelled)?
    {
        return Ok(());
    }
    if !write_segments(store, vault, &keys, false, cancelled)? {
        return Ok(());
    }
    store.with_tx(|tx| {
        if let Some(mut profile) = load_profile(tx)?
            && profile.joining
        {
            profile.joining = false;
            profile.restored_from = None;
            save_profile(tx, &profile)?;
            tx.execute("DELETE FROM sync_backup", [])?;
        }
        Ok(())
    })?;
    if keys.is_empty() {
        store.set_synced_state(state)?;
    }
    Ok(())
}

/// Writes the changes of `keys` to the outbox. Returns `false` if cancelled.
fn write_segments(
    store: &Store,
    vault: &Vault,
    keys: &[RecordKey],
    only_backup: bool,
    cancelled: &dyn Fn() -> bool,
) -> StoreResult<bool> {
    let mut keys = keys.iter().peekable();
    while keys.peek().is_some() {
        if cancelled() {
            return Ok(false);
        }
        store.with_tx(|tx| {
            let mut profile = load_profile(tx)?.ok_or(SyncError::NotConfigured)?;
            if !profile.joining {
                profile.last_hlc |= RESERVED_TICKS;
            }
            let file_id = new_blob_id()?;
            let mut ops = Vec::new();
            let mut bytes = 0;
            while let Some(key) = keys.next_if(|next| {
                let is_full = bytes >= SEGMENT_TARGET_BYTES || ops.len() >= SEGMENT_MAX_OPS;
                // A chat goes into one file with its fields. If that is lost, no device has the
                // chat without knowing that it must stay local or which preset limits it.
                !is_full
                    || (CONVERSATION_FIELDS.contains(&next.kind)
                        && ops.last().is_some_and(|op: &ChangeOp| op.id == next.id))
            }) {
                if let Some(op) = capture_record(tx, key, &mut profile, &file_id, only_backup)? {
                    bytes += serde_json::to_vec(&op)?.len();
                    ops.push(op);
                }
            }
            if ops.is_empty() {
                return Ok(());
            }
            let segment = Segment {
                version: SEGMENT_VERSION,
                device_id: profile.device_id.clone(),
                seq: profile.next_seq,
                file_id,
                causes: current_causes(tx, &profile.device_id)?,
                restored_from: profile.restored_from.clone().filter(|_| only_backup),
                ops,
            };
            let plaintext = serde_json::to_vec(&segment)?;
            if plaintext.len() > MAX_PLAINTEXT_BYTES {
                return Err(StoreError::corrupt(
                    "sync record",
                    "a single message is too large to sync",
                ));
            }
            let name = segment_name(&segment.device_id, segment.seq, &segment.file_id);
            let sealed = vault.seal_as(&segment.file_id, &name, &plaintext)?;
            add_file(tx, &segment)?;
            tx.execute(
                "INSERT INTO sync_outbox (file_id, changes, sealed) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    segment.file_id,
                    u32::try_from(segment.ops.len()).unwrap_or(u32::MAX),
                    sealed
                ],
            )?;
            profile.next_seq += 1;
            save_profile(tx, &profile)
        })?;
    }
    Ok(true)
}
