//! Merges one remote segment into the local database.
//!
//! The rules, in order:
//! * A change made with knowledge of the local version replaces it.
//! * Of two concurrent edits the later one wins on every device. The other is
//!   kept in `sync_conflicts` and, for content, as a visible copy.
//! * A deletion never removes something its author had not seen. The record
//!   stays and is announced again.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use super::capture::has_unsent_change;
use super::error::SyncError;
use super::records::{
    CONVERSATION_FIELDS, LocalRecord, RecordKey, RecordKind, SYNCED_PREFERENCES, delete_local,
    is_pristine_builtin, payload_hash, read_local, save_conflict_copy, write_local,
};
use super::state::{
    ChangeOp, KnownSegment, SeenClock, Segment, Shadow, SyncProfile, Version, add_segment,
    conversation_shadows, forget_conversation_children, get_shadow, last_segment, load_profile,
    put_shadow, save_profile,
};
use super::target::segment_name;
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
    /// This device.
    own_id: &'a str,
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

impl Merge<'_> {
    /// Whether the author of the segment knew about `version`.
    fn author_knew(&self, version: &Version) -> bool {
        version.device_id == self.author
            || self
                .seen
                .get(&version.device_id)
                .is_some_and(|seen| version.hlc <= *seen)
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

        let shadow = get_shadow(self.conn, &key)?;
        let Some(current) = shadow else {
            return self.write(&key, conversation_id.as_deref(), &op.payload, incoming);
        };
        let hash = payload_hash(&op.payload)?;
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
                self.keep_loser(&key, &local.payload, &current.version)?;
            }
            self.write(&key, conversation_id.as_deref(), &op.payload, incoming)
        } else {
            self.keep_loser(&key, &op.payload, &incoming)
        }
    }

    fn keep_loser(
        &mut self,
        key: &RecordKey,
        payload: &Value,
        version: &Version,
    ) -> StoreResult<()> {
        if is_pristine_builtin(key, payload)? {
            return Ok(());
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO sync_conflicts
                 (kind, record_id, device_id, hlc, conversation_id, payload_json, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                key.kind.as_str(),
                key.id,
                version.device_id,
                version.hlc,
                conversation_of(key, payload),
                serde_json::to_string(payload)?,
                chrono::Utc::now().timestamp_micros()
            ],
        )?;
        if key.kind == RecordKind::Preference {
            return Ok(());
        }
        let mut copied = false;
        if version.device_id == self.own_id {
            let seed = format!("{}|{}", version.device_id, version.hlc);
            if let Some(copy) = save_conflict_copy(self.conn, key, payload, &seed)? {
                copied = true;
                let conversation = payload.get("conversation_id").and_then(Value::as_str);
                self.changes.note(&copy, conversation);
            }
        }
        let what = describe(key, payload);
        self.changes.conflicts.push(if copied {
            format!("{what} was also changed on another device; your version was kept as a copy")
        } else {
            format!("{what} was changed on two devices; the later change was used")
        });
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
            Some(shadow) => self.author_knew(&shadow.version),
            None => local.is_none(),
        };
        let version = match shadow {
            Some(shadow) => shadow.version.max(incoming),
            None => incoming,
        };
        let is_conversation = key.kind == RecordKind::Conversation;
        if let Some(local) = &local {
            // An unmodified built-in holds nothing of the user's. Without this,
            // every newly joined device would bring back deleted built-ins.
            let known = known || is_pristine_builtin(key, &local.payload)?;
            if known && !(is_conversation && self.has_unknown_content(&key.id)?) {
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
        self.put(key, None, String::new(), version, true)
    }

    /// Whether a conversation holds anything the deleting device had not seen,
    /// including edits that were never captured and replies still streaming.
    fn has_unknown_content(&self, conversation_id: &str) -> StoreResult<bool> {
        if conversation_shadows(self.conn, conversation_id)?
            .iter()
            .any(|shadow| !self.author_knew(&shadow.version))
        {
            return Ok(true);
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
                unknown = message.status.is_in_progress()
                    || has_unsent_change(
                        &key,
                        Some(&record),
                        get_shadow(self.conn, &key)?.as_ref(),
                    )?;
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

/// Whether every change the author relied on has been applied here.
fn caught_up(conn: &Connection, profile: &SyncProfile, seen: &SeenClock) -> StoreResult<bool> {
    for (device, hlc) in seen {
        if *device == profile.device_id {
            continue;
        }
        if last_segment(conn, device)?.is_none_or(|known| known.last_hlc < *hlc) {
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
        return Err(SyncError::CorruptFile {
            file: segment_name(&segment.device_id, segment.seq),
            reason: "it does not continue the file before it, which was replaced".to_owned(),
        }
        .into());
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

    let own_id = profile.device_id.clone();
    let mut merge = Merge {
        conn,
        author: &segment.device_id,
        own_id: &own_id,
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
