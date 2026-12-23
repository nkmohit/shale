//! Turns local edits into change-log segments.
//!
//! Changes are found by comparing the tables with the last synced state rather
//! than by hooking every write path, so nothing that edits the database can
//! forget to report itself, and nothing is recorded while sync is off.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use rusqlite::Connection;

use super::records::{
    CONVERSATION_FIELDS, LocalRecord, RecordKey, RecordKind, SYNCED_PREFERENCES, is_initial_value,
    read_local,
};
use super::state::{
    ChangeOp, Origin, Segment, Shadow, SyncProfile, Version, all_shadows,
    forget_conversation_children, get_shadow, load_profile, newest_own_file_id, put_origin,
    put_shadow, save_profile, seen_clock,
};
use super::target::segment_name;
use super::vault::{MAX_PLAINTEXT_BYTES, Vault, blob_id};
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
        (Some(local), Some(shadow)) => shadow.deleted || shadow.hash != local.hash,
        (Some(local), None) => !is_initial_value(key, &local.payload)?,
        (None, Some(shadow)) => !shadow.deleted && key.kind.can_be_deleted(),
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
fn changed_keys(conn: &Connection) -> StoreResult<Vec<RecordKey>> {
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
    let folders = ids(conn, "SELECT id FROM folders ORDER BY sort_order, id")?;
    let conversations = ids(conn, "SELECT id FROM conversations ORDER BY created_at, id")?;

    for id in &folders {
        visit(RecordKey::new(RecordKind::Folder, id))?;
    }
    for id in &presets {
        visit(RecordKey::new(RecordKind::Preset, id))?;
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
                key.kind == kind && !shadow.deleted && !present.contains(key.id.as_str())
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
fn capture_record(
    conn: &Connection,
    key: &RecordKey,
    profile: &mut SyncProfile,
) -> StoreResult<Option<ChangeOp>> {
    let local = read_local(conn, key)?;
    let shadow = get_shadow(conn, key)?;
    if !has_unsent_change(key, local.as_ref(), shadow.as_ref())? {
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
            if get_shadow(conn, &required)?.is_none_or(|s| s.deleted) {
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
    let deleted = local.is_none();
    if deleted && key.kind == RecordKind::Conversation {
        forget_conversation_children(conn, &key.id)?;
    }
    let (payload, hash, conversation_id) = match local {
        Some(local) => (local.payload, local.hash, local.conversation_id),
        None => (serde_json::Value::Null, String::new(), None),
    };
    let version = Version {
        hlc: profile.last_hlc,
        device_id: profile.device_id.clone(),
    };
    put_shadow(
        conn,
        key,
        conversation_id.as_deref(),
        &Shadow {
            hash,
            version,
            deleted,
        },
    )?;
    Ok(Some(ChangeOp {
        kind: key.kind,
        id: key.id.clone(),
        hlc: profile.last_hlc,
        deleted,
        payload,
    }))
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
    let nothing_to_send = keys.is_empty();
    let mut keys = keys.into_iter().peekable();
    while keys.peek().is_some() {
        if cancelled() {
            return Ok(());
        }
        store.with_tx(|tx| {
            let mut profile = load_profile(tx)?.ok_or(SyncError::NotConfigured)?;
            if !profile.joining {
                profile.last_hlc |= RESERVED_TICKS;
            }
            let mut ops = Vec::new();
            let mut bytes = 0;
            while bytes < SEGMENT_TARGET_BYTES && ops.len() < SEGMENT_MAX_OPS {
                let Some(key) = keys.next() else { break };
                if let Some(op) = capture_record(tx, &key, &mut profile)? {
                    bytes += serde_json::to_vec(&op)?.len();
                    ops.push(op);
                }
            }
            let Some(last) = ops.last() else {
                return Ok(());
            };
            let last_hlc = last.hlc;
            let restored_from = profile
                .joining
                .then(|| profile.restored_from.clone())
                .flatten();
            if let Some(origin) = &restored_from {
                put_origin(
                    tx,
                    &profile.device_id,
                    &Origin {
                        device_id: origin.clone(),
                        last_hlc,
                    },
                )?;
            }
            let segment = Segment {
                version: SEGMENT_VERSION,
                device_id: profile.device_id.clone(),
                seq: profile.next_seq,
                previous: newest_own_file_id(tx, &profile.device_id)?,
                restored_from,
                file_id: String::new(),
                seen: seen_clock(tx, &profile.device_id)?,
                ops,
            };
            let plaintext = serde_json::to_vec(&segment)?;
            if plaintext.len() > MAX_PLAINTEXT_BYTES {
                return Err(StoreError::corrupt(
                    "sync record",
                    "a single message is too large to sync",
                ));
            }
            let context = segment_name(&segment.device_id, segment.seq);
            let sealed = vault.seal(&context, &plaintext)?;
            tx.execute(
                "INSERT INTO sync_outbox (seq, file_id, last_hlc, changes, sealed)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    segment.seq,
                    blob_id(&sealed),
                    last_hlc,
                    u32::try_from(segment.ops.len()).unwrap_or(u32::MAX),
                    sealed
                ],
            )?;
            profile.next_seq += 1;
            save_profile(tx, &profile)?;
            Ok(())
        })?;
    }
    store.with_tx(|tx| {
        if let Some(mut profile) = load_profile(tx)?
            && profile.joining
        {
            profile.joining = false;
            profile.restored_from = None;
            save_profile(tx, &profile)?;
        }
        Ok(())
    })?;
    if nothing_to_send {
        store.set_synced_state(state)?;
    }
    Ok(())
}
