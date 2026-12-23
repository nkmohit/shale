//! Merges one remote segment into the local database.
//!
//! The rules, in order:
//! * A change made with knowledge of the local version replaces it.
//! * Of two concurrent edits the later one wins on every device. The other is
//!   kept in `sync_conflicts` and, for content, as a visible copy.
//! * A deletion never removes something its author had not seen. The record
//!   stays and is announced again. The content of a restored backup counts as
//!   seen by everyone who has read later changes of the backed-up device.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::capture::has_unsent_change;
use super::error::SyncError;
use super::records::{
    CONVERSATION_FIELDS, LocalRecord, RecordKey, RecordKind, SYNCED_PREFERENCES, conflict_copy_key,
    delete_local, has_conflict_copies, is_pristine_builtin, is_unfinished_part, payload_hash,
    read_local, save_conflict_copy, write_local,
};
use super::state::{
    ChangeOp, KnownSegment, Origin, SeenClock, Segment, Shadow, SyncProfile, Version, add_segment,
    conversation_shadows, end_log, forget_conversation_children, get_shadow, has_log_ended,
    is_continued_elsewhere, is_own_id, last_segment, load_profile, origin_of, put_origin,
    put_shadow, save_profile,
};
use crate::error::{StoreError, StoreResult};
use crate::repo;

/// Result of offering a segment to the local database.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApplyOutcome {
    Applied,
    /// The segment builds on changes that have not arrived yet.
    WaitingForPeers,
    /// A record in it has an uncaptured local edit. Capture first, then retry.
    LocalEditsPending,
    /// The author has read files under this device's id that this database never
    /// wrote, so another copy of the database continued its log.
    OwnLogContinued,
    /// The segment follows a file that was replaced by another one.
    Discontinued,
    /// The same, but the author sends its content again under a new id, so
    /// nothing is missing.
    Superseded {
        /// Whether that was not known before.
        newly: bool,
    },
}

/// What a sync run changed locally.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub(crate) received: usize,
    pub(crate) conversations: BTreeSet<String>,
    pub(crate) deleted_conversations: BTreeSet<String>,
    pub(crate) presets: bool,
    pub(crate) prompt_templates: bool,
    pub(crate) preferences: bool,
    /// Sentences describing conflicts, for the user.
    pub(crate) conflicts: Vec<String>,
}

impl Changes {
    fn note(&mut self, key: &RecordKey, conversation_id: Option<&str>) {
        match key.kind {
            RecordKind::Preset => self.presets = true,
            RecordKind::PromptTemplate => self.prompt_templates = true,
            RecordKind::Preference => self.preferences = true,
            RecordKind::Folder => {}
            RecordKind::Conversation => {
                self.deleted_conversations.remove(&key.id);
                self.conversations.insert(key.id.clone());
            }
            _ => {
                self.conversations
                    .extend(conversation_id.map(str::to_owned));
            }
        }
    }

    /// Folds in the changes of a committed segment.
    pub(crate) fn merge(&mut self, other: Self) {
        self.received += other.received;
        for id in &other.deleted_conversations {
            self.conversations.remove(id);
        }
        for id in &other.conversations {
            self.deleted_conversations.remove(id);
        }
        self.conversations.extend(other.conversations);
        self.deleted_conversations
            .extend(other.deleted_conversations);
        self.presets |= other.presets;
        self.prompt_templates |= other.prompt_templates;
        self.preferences |= other.preferences;
        self.conflicts.extend(other.conflicts);
    }
}

struct Merge<'a> {
    conn: &'a Connection,
    /// Author of the segment being applied.
    author: &'a str,
    /// See [`SyncProfile::rereading`].
    rereading: bool,
    seen: &'a SeenClock,
    changes: &'a mut Changes,
    /// Messages inserted by this segment, as `(conversation, parent)`.
    inserted: Vec<(String, Option<String>)>,
}

/// Conversation that a change to `key` with this payload belongs to.
fn conversation_of<'a>(key: &'a RecordKey, payload: &'a Value) -> Option<&'a str> {
    match key.kind {
        RecordKind::Message => payload.get("conversation_id").and_then(Value::as_str),
        kind if kind.belongs_to_conversation() => Some(&key.id),
        _ => None,
    }
}

fn corrupt(reason: impl ToString) -> StoreError {
    StoreError::corrupt("sync record", reason)
}

/// Short human-readable name of a value for conflict messages.
fn describe(key: &RecordKey, payload: &Value) -> String {
    let field = |name: &str| {
        payload
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("untitled")
    };
    match key.kind {
        RecordKind::Folder => format!("folder \"{}\"", field("name")),
        RecordKind::Preset => format!("preset \"{}\"", field("name")),
        RecordKind::PromptTemplate => format!("prompt \"{}\"", field("title")),
        RecordKind::ConversationTitle => {
            format!("chat title \"{}\"", payload.as_str().unwrap_or("untitled"))
        }
        RecordKind::ConversationPinned => "a chat's pin state".to_owned(),
        RecordKind::ConversationFolder => "a chat's folder".to_owned(),
        RecordKind::ConversationPreset => "a chat's preset".to_owned(),
        RecordKind::Conversation => "a chat".to_owned(),
        RecordKind::Message => "a message".to_owned(),
        RecordKind::Preference => format!("the setting \"{}\"", key.id),
    }
}

fn changed_on_two_devices(key: &RecordKey, payload: &Value) -> String {
    let what = describe(key, payload);
    format!("{what} was changed on two devices; the later change was used")
}

impl Merge<'_> {
    /// Whether the author of the segment knew about `version`.
    fn author_knew(&self, version: &Version) -> bool {
        version.device_id == self.author
            || self
                .seen
                .get(&version.device_id)
                .is_some_and(|seen| version.hlc <= *seen)
    }

    /// Whether the author of `deletion` meant to delete `version` as well.
    ///
    /// Content of a restored backup counts as written by the backed-up device,
    /// which had newer states of it when it went on. See [`Origin`].
    fn deletion_covers(&self, deletion: &Version, version: &Version) -> StoreResult<bool> {
        if self.author_knew(version) {
            return Ok(true);
        }
        // Without the first condition, a device that got the content after the
        // deletion would decide differently.
        Ok(version < deletion
            && origin_of(self.conn, &version.device_id)?.is_some_and(|origin| {
                version.hlc <= origin.last_hlc
                    && self.author_knew(&Version {
                        hlc: version.hlc,
                        device_id: origin.device_id,
                    })
            }))
    }

    fn apply(&mut self, op: &ChangeOp) -> StoreResult<()> {
        let key = RecordKey::new(op.kind, op.id.clone());
        let incoming = Version {
            hlc: op.hlc,
            device_id: self.author.to_owned(),
        };
        if op.deleted {
            if !op.kind.can_be_deleted() {
                return Err(corrupt("unexpected deletion"));
            }
            return self.apply_deletion(&key, incoming);
        }
        if op.kind == RecordKind::Preference && !SYNCED_PREFERENCES.contains(&op.id.as_str()) {
            return Err(SyncError::Unsupported(format!("the setting \"{}\"", op.id)).into());
        }

        let conversation_id = conversation_of(&key, &op.payload).map(str::to_owned);
        if conversation_id.is_none() && op.kind == RecordKind::Message {
            return Err(corrupt("message without a conversation"));
        }
        if let Some(id) = &conversation_id {
            match get_shadow(self.conn, &RecordKey::new(RecordKind::Conversation, id))? {
                None => return Err(corrupt("change to an unknown conversation")),
                // The conversation was deleted by a device that had not seen
                // this change. The author still has the whole conversation and
                // announces all of it again once it sees that deletion.
                Some(shadow) if shadow.deleted => return Ok(()),
                Some(_) => {}
            }
        }

        let hash = payload_hash(&op.payload)?;
        if self.rereading {
            self.conn
                .prepare_cached(
                    "INSERT INTO sync_history (kind, id, hash, hlc, device_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(kind, id, hash) DO UPDATE SET
                         hlc = excluded.hlc, device_id = excluded.device_id
                     WHERE (excluded.hlc, excluded.device_id)
                         > (sync_history.hlc, sync_history.device_id)",
                )?
                .execute(params![
                    key.kind.as_str(),
                    key.id,
                    hash,
                    op.hlc,
                    self.author
                ])?;
        }
        let shadow = get_shadow(self.conn, &key)?;
        let Some(current) = shadow else {
            return self.write(&key, conversation_id.as_deref(), &op.payload, incoming);
        };
        if !current.deleted && current.hash == hash {
            let version = current.version.max(incoming);
            return self.put(&key, conversation_id.as_deref(), hash, version, false);
        }
        if self.author_knew(&current.version) {
            return self.write(&key, conversation_id.as_deref(), &op.payload, incoming);
        }

        // Concurrent. Every device compares the same two versions, so all of
        // them settle on the same winner without further messages.
        let incoming_wins = incoming > current.version;
        if current.deleted {
            // If the deletion is later, the author of this edit announces the
            // record again when it sees the deletion.
            return if incoming_wins {
                self.write(&key, conversation_id.as_deref(), &op.payload, incoming)
            } else {
                Ok(())
            };
        }
        let local = read_local(self.conn, &key)?;
        if incoming_wins {
            if let Some(local) = &local {
                self.keep_loser(&key, &local.payload, &current.version, &op.payload)?;
            }
            self.write(&key, conversation_id.as_deref(), &op.payload, incoming)
        } else {
            let winner = local.map_or(Value::Null, |local| local.payload);
            self.keep_loser(&key, &op.payload, &incoming, &winner)
        }
    }

    /// Records a losing value. While the log is read again, later files can show
    /// that it was no conflict, so it stays unsettled until the end. The same
    /// goes for values that this device wrote, under whatever id, because it
    /// makes a visible copy of them. See [`settle_losers`].
    fn keep_loser(
        &mut self,
        key: &RecordKey,
        payload: &Value,
        version: &Version,
        winner: &Value,
    ) -> StoreResult<()> {
        if is_pristine_builtin(key, payload)?
            || (key.kind == RecordKind::Message
                && !winner.is_null()
                && is_unfinished_part(payload, winner)?)
        {
            return Ok(());
        }
        let unsettled = self.rereading
            || (has_conflict_copies(key.kind) && is_own_id(self.conn, &version.device_id)?);
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO sync_conflicts
                 (kind, record_id, device_id, hlc, conversation_id, payload_json, recorded_at,
                  unsettled, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                key.kind.as_str(),
                key.id,
                version.device_id,
                version.hlc,
                conversation_of(key, payload),
                serde_json::to_string(payload)?,
                chrono::Utc::now().timestamp_micros(),
                unsettled,
                payload_hash(payload)?
            ],
        )?;
        // Reading a log again finds conflicts that were reported before.
        if added > 0 && !unsettled && key.kind != RecordKind::Preference {
            self.changes
                .conflicts
                .push(changed_on_two_devices(key, payload));
        }
        Ok(())
    }

    fn put(
        &self,
        key: &RecordKey,
        conversation_id: Option<&str>,
        hash: String,
        version: Version,
        deleted: bool,
    ) -> StoreResult<()> {
        put_shadow(
            self.conn,
            key,
            conversation_id,
            &Shadow {
                hash,
                version,
                deleted,
            },
        )
    }

    fn write(
        &mut self,
        key: &RecordKey,
        conversation_id: Option<&str>,
        payload: &Value,
        version: Version,
    ) -> StoreResult<()> {
        let is_new = read_local(self.conn, key)?.is_none();
        let adjusted = write_local(self.conn, key, payload)?;
        // Normally the shadow describes the row as this build reads it back,
        // which absorbs harmless re-encoding (float formatting). An adjusted
        // value keeps the remote hash instead, so the difference is sent.
        let hash = match read_local(self.conn, key)? {
            Some(local) if !adjusted => local.hash,
            _ => payload_hash(payload)?,
        };
        self.put(key, conversation_id, hash, version, false)?;
        if key.kind == RecordKind::Message
            && is_new
            && let Some(conversation) = conversation_id
        {
            let parent = payload.get("parent_id").and_then(Value::as_str);
            self.inserted
                .push((conversation.to_owned(), parent.map(str::to_owned)));
        }
        self.changes.note(key, conversation_id);
        Ok(())
    }

    fn apply_deletion(&mut self, key: &RecordKey, incoming: Version) -> StoreResult<()> {
        let shadow = get_shadow(self.conn, key)?;
        let local = read_local(self.conn, key)?;
        let known = match &shadow {
            Some(shadow) => self.deletion_covers(&incoming, &shadow.version)?,
            None => local.is_none(),
        };
        let is_conversation = key.kind == RecordKind::Conversation;
        if !is_conversation {
            self.drop_covered_losers(key, &incoming)?;
        }
        if let Some(local) = &local {
            // An unmodified built-in holds nothing of the user's. Without this,
            // every newly joined device would bring back deleted built-ins.
            let known = known || is_pristine_builtin(key, &local.payload)?;
            if known && !(is_conversation && self.has_unknown_content(&key.id, &incoming)?) {
                delete_local(self.conn, key)?;
                if is_conversation {
                    self.changes.conversations.remove(&key.id);
                    self.changes.deleted_conversations.insert(key.id.clone());
                } else {
                    self.changes.note(key, None);
                }
            } else {
                // Marking a present record as deleted makes the next capture
                // announce it again, with a version that beats the deletion.
                self.changes.conflicts.push(format!(
                    "{} was deleted on another device but changed here, so it was kept",
                    describe(key, &local.payload)
                ));
            }
        }
        if is_conversation {
            forget_conversation_children(self.conn, &key.id)?;
        }
        let version = match shadow {
            Some(shadow) => shadow.version.max(incoming),
            None => incoming,
        };
        self.put(key, None, String::new(), version, true)
    }

    /// Losing values of this device that [`settle_losers`] still has to deal with.
    fn unsettled_losers(&self, column: &str, id: &str) -> StoreResult<Vec<Version>> {
        let sql = format!(
            "SELECT hlc, device_id FROM sync_conflicts
             WHERE {column} = ?1 AND unsettled = 1
               AND device_id IN (SELECT device_id FROM sync_own_ids)
               AND NOT {IS_EARLIER_STATE}"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![id], |r| {
            Ok(Version {
                hlc: r.get(0)?,
                device_id: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Without this, the copy of an old value would bring back a deleted record.
    fn drop_covered_losers(&self, key: &RecordKey, deletion: &Version) -> StoreResult<()> {
        for version in self.unsettled_losers("record_id", &key.id)? {
            if self.deletion_covers(deletion, &version)? {
                self.conn.execute(
                    "DELETE FROM sync_conflicts
                     WHERE kind = ?1 AND record_id = ?2 AND device_id = ?3 AND hlc = ?4",
                    params![key.kind.as_str(), key.id, version.device_id, version.hlc],
                )?;
            }
        }
        Ok(())
    }

    /// Whether a conversation holds anything the deleting device had not seen,
    /// including edits that were never captured and replies still streaming.
    fn has_unknown_content(&self, conversation_id: &str, deletion: &Version) -> StoreResult<bool> {
        let versions = conversation_shadows(self.conn, conversation_id)?
            .into_iter()
            .map(|shadow| shadow.version)
            .chain(self.unsettled_losers("conversation_id", conversation_id)?);
        for version in versions {
            if !self.deletion_covers(deletion, &version)? {
                return Ok(true);
            }
        }
        for field in CONVERSATION_FIELDS {
            let key = RecordKey::new(field, conversation_id);
            let local = read_local(self.conn, &key)?;
            if has_unsent_change(&key, local.as_ref(), get_shadow(self.conn, &key)?.as_ref())? {
                return Ok(true);
            }
        }
        let mut unknown = false;
        repo::for_each_message_in(self.conn, conversation_id, |message| {
            if !unknown {
                let key = RecordKey::new(RecordKind::Message, message.id.to_string());
                let record = LocalRecord::message(&message)?;
                let shadow = get_shadow(self.conn, &key)?;
                // A restored database can have been used before its first sync.
                // What was written after the deletion did not come from the
                // backup.
                let written_later = shadow.as_ref().is_some_and(|shadow| {
                    !self.author_knew(&shadow.version)
                        && message.created_at.timestamp_millis() > deletion.hlc >> 16
                });
                unknown = written_later
                    || message.status.is_in_progress()
                    || has_unsent_change(&key, Some(&record), shadow.as_ref())?;
            }
            Ok(())
        })?;
        Ok(unknown)
    }

    /// Moves the visible branch forward when it was continued elsewhere. A user
    /// looking at a different branch is left where they are.
    fn advance_active_leaves(&self) -> StoreResult<()> {
        let conversations: BTreeSet<&String> = self.inserted.iter().map(|(id, _)| id).collect();
        for conversation in conversations {
            let leaf: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT active_leaf FROM conversations WHERE id = ?1",
                    params![conversation],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(leaf) = leaf else { continue };
            let start = match leaf {
                // The clocks of two devices can disagree, so the newest message
                // may already have an answer. The walk below finds it.
                None => self
                    .conn
                    .query_row(
                        "SELECT id FROM messages WHERE conversation_id = ?1
                         ORDER BY created_at DESC, id DESC LIMIT 1",
                        params![conversation],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?,
                Some(leaf) => {
                    let continued = self
                        .inserted
                        .iter()
                        .any(|(_, parent)| parent.as_deref() == Some(leaf.as_str()));
                    continued.then_some(leaf)
                }
            };
            let Some(mut tip) = start else { continue };
            while let Some(child) = self
                .conn
                .prepare_cached(
                    "SELECT id FROM messages WHERE parent_id = ?1
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                )?
                .query_row(params![tip], |r| r.get::<_, String>(0))
                .optional()?
            {
                tip = child;
            }
            self.conn.execute(
                "UPDATE conversations SET active_leaf = ?2 WHERE id = ?1",
                params![conversation, tip],
            )?;
        }
        Ok(())
    }
}

/// Condition for a losing value that the log also contains as a later change.
/// Such a value is an earlier state of its record and was no conflict.
const IS_EARLIER_STATE: &str = "EXISTS (
    SELECT 1 FROM sync_history AS h
    WHERE h.kind = sync_conflicts.kind AND h.id = sync_conflicts.record_id
      AND h.hash = sync_conflicts.hash
      AND (h.hlc, h.device_id) > (sync_conflicts.hlc, sync_conflicts.device_id))";

/// Reports the losing values that were not dealt with yet and makes the visible
/// copies of those that this device wrote. Returns the number of changed records.
pub(crate) fn settle_losers(conn: &Connection, changes: &mut Changes) -> StoreResult<usize> {
    conn.execute(
        &format!("DELETE FROM sync_conflicts WHERE unsettled = 1 AND {IS_EARLIER_STATE}"),
        [],
    )?;
    conn.execute("DELETE FROM sync_history", [])?;
    let mut stmt = conn.prepare(
        "SELECT rowid, kind, record_id, device_id, hlc, payload_json FROM sync_conflicts
         WHERE unsettled = 1 ORDER BY recorded_at, kind, record_id, hlc",
    )?;
    let mut rows = stmt.query([])?;
    let mut pending = Vec::new();
    while let Some(r) = rows.next()? {
        let key = RecordKey::new(
            RecordKind::parse(&r.get::<_, String>(1)?)?,
            r.get::<_, String>(2)?,
        );
        let version = Version {
            device_id: r.get(3)?,
            hlc: r.get(4)?,
        };
        let payload: Value = repo::parse_json("sync conflict", &r.get::<_, String>(5)?)?;
        pending.push((r.get::<_, i64>(0)?, key, version, payload));
    }
    let mut changed = 0;
    for (row, key, version, payload) in pending {
        let conversation = payload.get("conversation_id").and_then(Value::as_str);
        let is_own = is_own_id(conn, &version.device_id)?;
        if is_own
            && key.kind == RecordKind::Message
            && let Some(current) = read_local(conn, &key)?
            && is_unfinished_part(&current.payload, &payload)?
        {
            // Every device now has the cut-off state of a message that is
            // complete here. The next capture sends the complete one.
            write_local(conn, &key, &payload)?;
            conn.execute("DELETE FROM sync_conflicts WHERE rowid = ?1", params![row])?;
            changes.note(&key, conversation);
            changed += 1;
            continue;
        }
        conn.execute(
            "UPDATE sync_conflicts SET unsettled = 0 WHERE rowid = ?1",
            params![row],
        )?;
        if !is_own || !has_conflict_copies(key.kind) {
            if key.kind != RecordKind::Preference {
                changes
                    .conflicts
                    .push(changed_on_two_devices(&key, &payload));
            }
            continue;
        }
        let copy = conflict_copy_key(&key, &version)?;
        // If it is known, it was made before, and may have been deleted since.
        if get_shadow(conn, &copy)?.is_none() && read_local(conn, &copy)?.is_none() {
            save_conflict_copy(conn, &key, &payload, &version)?;
            changes.note(&copy, conversation);
            changes.conflicts.push(format!(
                "{} was also changed on another device; your version was kept as a copy",
                describe(&key, &payload)
            ));
            changed += 1;
        }
    }
    Ok(changed)
}

/// Whether every change the author relied on has been applied here.
fn caught_up(conn: &Connection, profile: &SyncProfile, seen: &SeenClock) -> StoreResult<bool> {
    for (device, hlc) in seen {
        if *device == profile.device_id {
            continue;
        }
        if last_segment(conn, device)?.is_none_or(|known| known.last_hlc < *hlc)
            && !has_log_ended(conn, device)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Applies `segment` in the caller's transaction. Any error must roll it back.
pub(crate) fn apply_segment(
    conn: &Connection,
    segment: &Segment,
    changes: &mut Changes,
) -> StoreResult<ApplyOutcome> {
    let mut profile: SyncProfile = load_profile(conn)?.ok_or(SyncError::NotConfigured)?;
    let previous = last_segment(conn, &segment.device_id)?;
    if segment.seq != previous.as_ref().map_or(0, |known| known.seq) + 1 {
        // Another process sharing this database got here first.
        return Ok(ApplyOutcome::Applied);
    }
    if segment.previous.as_ref() != previous.as_ref().map(|known| &known.file_id) {
        return Ok(if is_continued_elsewhere(conn, &segment.device_id)? {
            ApplyOutcome::Superseded {
                newly: end_log(conn, &segment.device_id)?,
            }
        } else {
            ApplyOutcome::Discontinued
        });
    }
    let own_sent = last_segment(conn, &profile.device_id)?.map_or(0, |known| known.last_hlc);
    if segment
        .seen
        .get(&profile.device_id)
        .is_some_and(|seen| *seen > own_sent)
    {
        return Ok(ApplyOutcome::OwnLogContinued);
    }
    if !caught_up(conn, &profile, &segment.seen)? {
        return Ok(ApplyOutcome::WaitingForPeers);
    }
    // The conversation of a change counts as well: if it was just deleted here,
    // nothing of the change may be stored, not even as a conflict value.
    let mut touched = BTreeSet::new();
    for op in &segment.ops {
        let key = RecordKey::new(op.kind, op.id.clone());
        if let Some(id) = conversation_of(&key, &op.payload) {
            touched.insert(RecordKey::new(RecordKind::Conversation, id));
        }
        touched.insert(key);
    }
    for key in &touched {
        let local = read_local(conn, key)?;
        if has_unsent_change(key, local.as_ref(), get_shadow(conn, key)?.as_ref())? {
            return Ok(ApplyOutcome::LocalEditsPending);
        }
    }

    let mut merge = Merge {
        conn,
        author: &segment.device_id,
        rereading: profile.rereading,
        seen: &segment.seen,
        changes,
        inserted: Vec::new(),
    };
    let mut last_hlc = previous.map_or(0, |known| known.last_hlc);
    for op in &segment.ops {
        // The upper bound keeps `last_hlc + 1` from ever overflowing.
        if op.hlc <= last_hlc || op.hlc > i64::MAX / 2 {
            return Err(corrupt("changes are out of order"));
        }
        last_hlc = op.hlc;
        merge.apply(op)?;
    }
    merge.advance_active_leaves()?;
    changes.received += segment.ops.len();
    if let Some(origin) = &segment.restored_from {
        put_origin(
            conn,
            &segment.device_id,
            &Origin {
                device_id: origin.clone(),
                last_hlc,
            },
        )?;
    }
    add_segment(
        conn,
        &segment.device_id,
        &KnownSegment {
            seq: segment.seq,
            file_id: segment.file_id.clone(),
            last_hlc,
        },
    )?;
    profile.last_hlc = profile.last_hlc.max(last_hlc);
    save_profile(conn, &profile)?;
    Ok(ApplyOutcome::Applied)
}
