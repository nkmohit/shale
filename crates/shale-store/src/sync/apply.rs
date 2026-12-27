//! Merges files of other devices into the local database.
//!
//! What ends up in the database depends only on the set of files that were
//! applied, not on their order. The rules are described in [`super::log`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use shale_core::Message;

use super::capture::has_unsent_change;
use super::error::SyncError;
use super::log::{
    Deletion, FileRef, Knowledge, Segment, add_deletion, add_file, deleted_keys, deletions_of,
    follows, is_applied, is_covered, missing_causes,
};
use super::records::{
    CONVERSATION_FIELDS, LocalRecord, RecordKey, RecordKind, SYNCED_PREFERENCES, conflict_copy_key,
    delete_local, has_conflict_copies, is_pristine_builtin, is_unfinished_part, payload_hash,
    read_local, row_exists, save_conflict_copy, write_local,
};
use super::state::{
    ChangeOp, DeferredFolderParent, DeferredFolderParents, Shadow, SyncProfile, Version,
    absent_records, conversation_shadows, get_shadow, is_own_file, lacks_content, load_profile,
    mark_conversation_absent, put_shadow, save_profile,
};
use crate::error::{StoreError, StoreResult};
use crate::repo;

/// Result of offering a file to the local database.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ApplyOutcome {
    Applied,
    /// The file builds on others that have not arrived yet.
    Waiting(Vec<FileRef>),
    /// A record in it has an uncaptured local edit. Capture first, then retry.
    LocalEditsPending,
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

/// Messages that were inserted, as `(conversation, parent)`.
type Inserted = Vec<(String, Option<String>)>;

struct Merge<'a> {
    conn: &'a Connection,
    /// Id of the file being applied.
    file_id: &'a str,
    known: Knowledge,
    /// See [`SyncProfile::rereading`].
    rereading: bool,
    changes: &'a mut Changes,
    inserted: Inserted,
    /// Conversations that have to be checked at the end, and whether this file
    /// deletes them.
    touched: BTreeMap<String, bool>,
    /// Persisted and newly encountered folder records whose `parent_id` was absent when written.
    deferred_folder_parents: DeferredFolderParents,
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
        RecordKind::DeletedPresetServers => "the servers of a deleted preset".to_owned(),
        RecordKind::PromptTemplate => format!("prompt \"{}\"", field("title")),
        RecordKind::ConversationTitle => {
            format!("chat title \"{}\"", payload.as_str().unwrap_or("untitled"))
        }
        RecordKind::ConversationPinned => "a chat's pin state".to_owned(),
        RecordKind::ConversationArchived => "a chat's archive state".to_owned(),
        RecordKind::ConversationTags => "a chat's tags".to_owned(),
        RecordKind::ConversationFolder => "a chat's folder".to_owned(),
        RecordKind::ConversationPreset => "a chat's preset".to_owned(),
        RecordKind::ConversationFolderSetup => "the folder instructions of a chat".to_owned(),
        RecordKind::ConversationLocalOnly => "whether a chat stays local".to_owned(),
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
    fn apply(&mut self, op: &ChangeOp) -> StoreResult<()> {
        let key = RecordKey::new(op.kind, op.id.clone());
        let incoming = Version {
            hlc: op.hlc,
            file_id: self.file_id.to_owned(),
        };
        if op.deleted {
            if !op.kind.can_be_deleted() {
                return Err(corrupt("unexpected deletion"));
            }
            return self.apply_deletion(&key, &incoming);
        }
        if op.kind == RecordKind::Preference && !SYNCED_PREFERENCES.contains(&op.id.as_str()) {
            return Err(SyncError::Unsupported(format!("the setting \"{}\"", op.id)).into());
        }

        let conversation_id = conversation_of(&key, &op.payload);
        if conversation_id.is_none() && op.kind == RecordKind::Message {
            return Err(corrupt("message without a conversation"));
        }
        if op.kind == RecordKind::Conversation {
            self.touched.entry(key.id.clone()).or_default();
        } else if let Some(id) = conversation_id {
            self.touched.entry(id.to_owned()).or_default();
        }

        let hash = payload_hash(&op.payload)?;
        if self.rereading {
            self.conn
                .prepare_cached(
                    "INSERT INTO sync_history (kind, id, hash, hlc, file_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(kind, id, hash) DO UPDATE SET
                         hlc = excluded.hlc, file_id = excluded.file_id
                     WHERE (excluded.hlc, excluded.file_id)
                         > (sync_history.hlc, sync_history.file_id)",
                )?
                .execute(params![
                    key.kind.as_str(),
                    key.id,
                    hash,
                    op.hlc,
                    self.file_id
                ])?;
        }
        let Some(current) = get_shadow(self.conn, &key)? else {
            return self.take(&key, conversation_id, &op.payload, hash, incoming);
        };
        if current.hash == hash {
            let advanced = incoming > current.version;
            let version = current.version.max(incoming);
            if current.absent {
                return self.take(&key, conversation_id, &op.payload, hash, version);
            }
            if key.kind == RecordKind::Folder && advanced {
                self.deferred_folder_parents.remove(&key.id);
            }
            return put_shadow(
                self.conn,
                &key,
                conversation_id,
                &Shadow {
                    hash,
                    version,
                    absent: false,
                },
            );
        }
        if incoming > current.version {
            // An author picks a later time than any it knew, so this is either
            // the next state of the value or the winner of a conflict.
            if self.was_deleted_here(&key, &current, conversation_id)? {
                // It stays deleted, and only the bookkeeping moves on.
                return put_shadow(
                    self.conn,
                    &key,
                    conversation_id,
                    &Shadow {
                        hash,
                        version: incoming,
                        absent: false,
                    },
                );
            }
            if !current.absent
                && !self.known.knows(self.conn, &current.version.file_id)?
                && let Some(local) = read_local(self.conn, &key)?
            {
                self.keep_loser(&key, &local.payload, &current.version, &op.payload)?;
            }
            return self.take(&key, conversation_id, &op.payload, hash, incoming);
        }
        // A file that turned up late can hold an earlier state.
        if follows(self.conn, &current.version.file_id, self.file_id)? {
            return Ok(());
        }
        let winner = read_local(self.conn, &key)?.map_or(Value::Null, |local| local.payload);
        self.keep_loser(&key, &op.payload, &incoming, &winner)
    }

    /// Whether the user deleted this message on its own here. Nobody else learns that, so a
    /// later change of it elsewhere must not bring it back.
    fn was_deleted_here(
        &self,
        key: &RecordKey,
        current: &Shadow,
        conversation_id: Option<&str>,
    ) -> StoreResult<bool> {
        Ok(key.kind == RecordKind::Message
            && !current.absent
            && !row_exists(self.conn, "messages", &key.id)?
            && match conversation_id {
                Some(id) => row_exists(self.conn, "conversations", id)?,
                None => false,
            })
    }

    /// Makes `payload` the value of a record, unless the record was deleted.
    fn take(
        &mut self,
        key: &RecordKey,
        conversation_id: Option<&str>,
        payload: &Value,
        hash: String,
        version: Version,
    ) -> StoreResult<()> {
        let conn = self.conn;
        let has_place = match (key.kind, conversation_id) {
            (RecordKind::Conversation, _) => {
                row_exists(conn, "conversations", &key.id)? || {
                    let deletions = deletions_of(conn, key)?;
                    !is_covered(conn, &deletions, &version)?
                }
            }
            (_, Some(conversation)) => {
                row_exists(conn, "conversations", conversation)?
                    && match (key.kind, parent_of(payload)) {
                        (RecordKind::Message, Some(parent)) => {
                            row_exists(conn, "messages", parent)?
                        }
                        _ => true,
                    }
            }
            _ => !is_covered(conn, &deletions_of(conn, key)?, &version)?,
        };
        if has_place {
            write_record(
                conn,
                key,
                conversation_id,
                payload,
                version.clone(),
                self.changes,
                &mut self.inserted,
            )?;
            if key.kind == RecordKind::Folder {
                note_folder_parent(
                    conn,
                    &mut self.deferred_folder_parents,
                    &key.id,
                    payload,
                    version,
                    hash,
                )?;
            }
            return Ok(());
        }
        // For a part of a conversation, `reconcile` decides whether it is needed.
        if conversation_id.is_none()
            && key.kind != RecordKind::Conversation
            && read_local(conn, key)?.is_some()
        {
            delete_local(conn, key)?;
            self.changes.note(key, None);
        }
        if key.kind == RecordKind::Folder {
            self.deferred_folder_parents.remove(&key.id);
        }
        put_shadow(
            conn,
            key,
            conversation_id,
            &Shadow {
                hash,
                version,
                absent: true,
            },
        )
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
        // Both values of a server limit count, so none is lost.
        if key.kind == RecordKind::DeletedPresetServers
            || is_pristine_builtin(key, payload)?
            || (key.kind == RecordKind::Message
                && !winner.is_null()
                && is_unfinished_part(payload, winner)?)
        {
            return Ok(());
        }
        let own = is_own_file(self.conn, &version.file_id)?;
        let conversation = conversation_of(key, payload);
        // Nothing of a deleted record is kept, unless its deletion did not cover
        // this value. The device that wrote it then brings it back.
        let (deletable, is_here) = match conversation {
            Some(id) => (
                RecordKey::new(RecordKind::Conversation, id),
                row_exists(self.conn, "conversations", id)?,
            ),
            None => (key.clone(), !winner.is_null()),
        };
        if !is_here
            && (!own
                || !has_conflict_copies(key.kind)
                || is_covered(self.conn, &deletions_of(self.conn, &deletable)?, version)?)
        {
            return Ok(());
        }
        let unsettled = self.rereading || (has_conflict_copies(key.kind) && own);
        let added = self.conn.execute(
            "INSERT OR IGNORE INTO sync_conflicts
                 (kind, record_id, file_id, hlc, conversation_id, payload_json, recorded_at,
                  own, unsettled, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                key.kind.as_str(),
                key.id,
                version.file_id,
                version.hlc,
                conversation,
                serde_json::to_string(payload)?,
                chrono::Utc::now().timestamp_micros(),
                own,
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

    fn apply_deletion(&mut self, key: &RecordKey, incoming: &Version) -> StoreResult<()> {
        add_deletion(self.conn, key, incoming)?;
        if key.kind == RecordKind::Conversation {
            self.touched.insert(key.id.clone(), true);
            return Ok(());
        }
        if delete_if_covered(self.conn, key, self.changes)? {
            if key.kind == RecordKind::Folder {
                self.deferred_folder_parents.remove(&key.id);
            }
        } else if let Some(local) = read_local(self.conn, key)? {
            self.changes.conflicts.push(kept(key, &local.payload));
        }
        Ok(())
    }
}

fn kept(key: &RecordKey, payload: &Value) -> String {
    format!(
        "{} was deleted on another device but changed here, so it was kept",
        describe(key, payload)
    )
}

fn parent_of(message: &Value) -> Option<&str> {
    message.get("parent_id").and_then(Value::as_str)
}

/// Stores a value that is known to have a place.
fn write_record(
    conn: &Connection,
    key: &RecordKey,
    conversation_id: Option<&str>,
    payload: &Value,
    version: Version,
    changes: &mut Changes,
    inserted: &mut Inserted,
) -> StoreResult<()> {
    let is_new = read_local(conn, key)?.is_none();
    let adjusted = write_local(conn, key, payload)?;
    // Normally the shadow describes the row as this build reads it back,
    // which absorbs harmless re-encoding. An adjusted value keeps the remote
    // hash instead, so the difference is sent.
    let hash = match read_local(conn, key)? {
        Some(local) if !adjusted => local.hash,
        _ => payload_hash(payload)?,
    };
    put_shadow(
        conn,
        key,
        conversation_id,
        &Shadow {
            hash,
            version,
            absent: false,
        },
    )?;
    if key.kind == RecordKind::Message
        && is_new
        && let Some(conversation) = conversation_id
    {
        inserted.push((
            conversation.to_owned(),
            parent_of(payload).map(str::to_owned),
        ));
    }
    changes.note(key, conversation_id);
    Ok(())
}

/// Deletes a folder, preset or prompt if a deletion covers its present value.
/// Returns whether nothing is left of it.
fn delete_if_covered(
    conn: &Connection,
    key: &RecordKey,
    changes: &mut Changes,
) -> StoreResult<bool> {
    let shadow = get_shadow(conn, key)?;
    let local = read_local(conn, key)?;
    let Some(shadow) = shadow.filter(|shadow| !shadow.absent) else {
        return Ok(local.is_none());
    };
    if has_unsent_change(key, local.as_ref(), Some(&shadow))?
        || !is_covered(conn, &deletions_of(conn, key)?, &shadow.version)?
    {
        return Ok(false);
    }
    delete_local(conn, key)?;
    put_shadow(
        conn,
        key,
        None,
        &Shadow {
            absent: true,
            ..shadow
        },
    )?;
    changes.note(key, None);
    Ok(true)
}

/// Losing values of this device that [`settle_losers`] still turns into copies.
fn has_unsettled_loser(
    conn: &Connection,
    conversation_id: &str,
    deletions: &[Deletion],
) -> StoreResult<bool> {
    let sql = format!(
        "SELECT hlc, file_id FROM sync_conflicts
         WHERE conversation_id = ?1 AND kind = ?2 AND own = 1 AND unsettled = 1
           AND NOT {IS_EARLIER_STATE}"
    );
    let versions: Vec<Version> = conn
        .prepare_cached(&sql)?
        .query_map(
            params![conversation_id, RecordKind::Message.as_str()],
            |r| {
                Ok(Version {
                    hlc: r.get(0)?,
                    file_id: r.get(1)?,
                })
            },
        )?
        .collect::<Result<_, _>>()?;
    for version in versions {
        if !is_covered(conn, deletions, &version)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a value only takes a chat out of its folder. That also happens by
/// itself when a folder is deleted, so it does not protect the chat.
fn only_leaves_folder(key: &RecordKey, hash: &str) -> StoreResult<bool> {
    Ok(key.kind == RecordKind::ConversationFolder && hash == payload_hash(&Value::Null)?)
}

/// Whether anything in a conversation was not known to those who deleted it.
fn is_alive(conn: &Connection, conversation_id: &str) -> StoreResult<bool> {
    let key = RecordKey::new(RecordKind::Conversation, conversation_id);
    let deletions = deletions_of(conn, &key)?;
    if deletions.is_empty() {
        return Ok(true);
    }
    for (key, shadow) in conversation_shadows(conn, conversation_id)? {
        if !is_covered(conn, &deletions, &shadow.version)?
            && !only_leaves_folder(&key, &shadow.hash)?
        {
            return Ok(true);
        }
    }
    has_unsettled_loser(conn, conversation_id, &deletions)
}

/// Whether a conversation holds something that was never captured, such as a
/// reply that is still being written.
fn has_unsent_content(conn: &Connection, conversation_id: &str) -> StoreResult<bool> {
    for field in CONVERSATION_FIELDS {
        let key = RecordKey::new(field, conversation_id);
        let Some(local) = read_local(conn, &key)? else {
            continue;
        };
        if has_unsent_change(&key, Some(&local), get_shadow(conn, &key)?.as_ref())?
            && !only_leaves_folder(&key, &local.hash)?
        {
            return Ok(true);
        }
    }
    let mut unsent = false;
    repo::for_each_message_in(conn, conversation_id, |message| {
        if !unsent {
            let key = RecordKey::new(RecordKind::Message, message.id.to_string());
            unsent = message.status.is_in_progress()
                || has_unsent_change(
                    &key,
                    Some(&LocalRecord::message(&message)?),
                    get_shadow(conn, &key)?.as_ref(),
                )?;
        }
        Ok(())
    })?;
    Ok(unsent)
}

/// Brings the stored conversation in line with the log: deletes it if deletions
/// cover all of it, and otherwise notes whether parts of it must be fetched.
fn reconcile(
    conn: &Connection,
    conversation_id: &str,
    just_deleted: bool,
    changes: &mut Changes,
) -> StoreResult<()> {
    let key = RecordKey::new(RecordKind::Conversation, conversation_id);
    let is_here = row_exists(conn, "conversations", conversation_id)?;
    let alive = is_alive(conn, conversation_id)?;
    if !alive && !(is_here && has_unsent_content(conn, conversation_id)?) {
        if is_here {
            delete_local(conn, &key)?;
            changes.conversations.remove(conversation_id);
            changes
                .deleted_conversations
                .insert(conversation_id.to_owned());
        }
        return mark_conversation_absent(conn, conversation_id);
    }
    if is_here && just_deleted {
        changes.conflicts.push(kept(&key, &Value::Null));
    }
    let lacks_content = alive && lacks_content(conn, conversation_id)?;
    conn.execute(
        if lacks_content {
            "INSERT OR IGNORE INTO sync_incomplete (conversation_id) VALUES (?1)"
        } else {
            "DELETE FROM sync_incomplete WHERE conversation_id = ?1"
        },
        params![conversation_id],
    )?;
    Ok(())
}

/// Moves the visible branch forward when it was continued elsewhere. A user
/// looking at a different branch is left where they are.
fn advance_active_leaves(conn: &Connection, inserted: &Inserted) -> StoreResult<()> {
    let conversations: BTreeSet<&String> = inserted.iter().map(|(id, _)| id).collect();
    for conversation in conversations {
        let leaf: Option<Option<String>> = conn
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
            None => conn
                .query_row(
                    "SELECT id FROM messages WHERE conversation_id = ?1
                     ORDER BY created_at DESC, id DESC LIMIT 1",
                    params![conversation],
                    |r| r.get::<_, String>(0),
                )
                .optional()?,
            Some(leaf) => {
                let continued = inserted
                    .iter()
                    .any(|(_, parent)| parent.as_deref() == Some(leaf.as_str()));
                continued.then_some(leaf)
            }
        };
        let Some(mut tip) = start else { continue };
        while let Some(child) = conn
            .prepare_cached(
                "SELECT id FROM messages WHERE parent_id = ?1
                 ORDER BY created_at DESC, id DESC LIMIT 1",
            )?
            .query_row(params![tip], |r| r.get::<_, String>(0))
            .optional()?
        {
            tip = child;
        }
        repo::move_active_leaf_tx(
            conn,
            repo::parse_id("conversation id", conversation)?,
            Some(repo::parse_id("message id", &tip)?),
        )?;
    }
    Ok(())
}

/// Content of a conversation that has to be read from the log.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    pub(crate) key: RecordKey,
    pub(crate) version: Version,
}

/// Must run before the first of the messages in `payloads` is inserted.
fn keep_branch_choices<'p>(
    conn: &Connection,
    payloads: impl Iterator<Item = (RecordKind, &'p Value)>,
) -> StoreResult<()> {
    let mut added = Vec::new();
    for (_, payload) in payloads.filter(|(kind, _)| *kind == RecordKind::Message) {
        // One that cannot be read is reported when it is applied.
        if let Ok(message) = serde_json::from_value::<Message>(payload.clone())
            && row_exists(conn, "conversations", &message.conversation_id.to_string())?
            && !row_exists(conn, "messages", &message.id.to_string())?
        {
            added.push(message);
        }
    }
    repo::keep_branch_choices_before_insert_tx(conn, &added)
}

/// Lists what an incomplete conversation lacks. `found` is what was read so far.
/// A message can also need parents that were deleted here on their own.
pub(crate) fn wanted_content(
    conn: &Connection,
    conversation_id: &str,
    found: &HashMap<RecordKey, (Version, Value)>,
) -> StoreResult<Vec<Wanted>> {
    let mut wanted = Vec::new();
    let parents: HashSet<&str> = found
        .values()
        .filter_map(|(_, payload)| parent_of(payload))
        .collect();
    for (key, shadow) in conversation_shadows(conn, conversation_id)? {
        let is_needed = shadow.absent
            || (key.kind == RecordKind::Message
                && parents.contains(key.id.as_str())
                && !row_exists(conn, "messages", &key.id)?);
        if is_needed && !found.contains_key(&key) {
            wanted.push(Wanted {
                key,
                version: shadow.version,
            });
        }
    }
    Ok(wanted)
}

/// Folders, presets and prompts that are missing here although nobody deleted them.
pub(crate) fn wanted_records(conn: &Connection) -> StoreResult<Vec<Wanted>> {
    let mut wanted = Vec::new();
    for (key, version) in absent_records(conn)? {
        if !is_covered(conn, &deletions_of(conn, &key)?, &version)? {
            wanted.push(Wanted { key, version });
        }
    }
    Ok(wanted)
}

/// Records or clears a folder's deferred `parent_id` link after `write_record` wrote it.
fn note_folder_parent(
    conn: &Connection,
    deferred: &mut DeferredFolderParents,
    folder_id: &str,
    payload: &Value,
    version: Version,
    remote_payload_hash: String,
) -> StoreResult<()> {
    match parent_of(payload)
        .map(|raw| repo::parse_id::<shale_core::FolderId>("folder parent", raw))
        .transpose()?
    {
        Some(parent_id) => {
            let parent_id = parent_id.to_string();
            if parent_id != folder_id && !row_exists(conn, "folders", &parent_id)? {
                deferred.insert(
                    folder_id.to_owned(),
                    DeferredFolderParent {
                        parent_id,
                        version,
                        payload_hash: remote_payload_hash,
                    },
                );
            } else {
                deferred.remove(folder_id);
            }
        }
        None => {
            deferred.remove(folder_id);
        }
    }
    Ok(())
}

/// Links deferred folder `parent_id` values once all records in a segment or reconciliation
/// batch have been applied, and persists any still-waiting links for later segments.
///
/// - When the parent exists and satisfies cycle/depth constraints, `parent_id` is stored, the
///   shadow hash is refreshed to match the local row, and the pending entry is cleared.
/// - When the link violates cycle/depth constraints (`InvalidInput`) or the parent is covered by
///   a deletion, the shadow keeps the remote hash so the flattening propagates consistently, and
///   the pending entry is cleared.
/// - When the child was deleted, superseded by a newer version, or edited locally, the stale
///   pending entry is cleared without touching the local row.
/// - When the parent is simply absent and not deleted, the shadow keeps the local hash (`NULL`
///   parent) so this device does not rebroadcast `parent_id = NULL` and wipe nesting elsewhere,
///   and the pending entry stays persisted until the parent or a superseding change arrives.
fn resolve_deferred_folder_parents(
    conn: &Connection,
    mut deferred: DeferredFolderParents,
) -> StoreResult<()> {
    if deferred.is_empty() {
        return deferred.save(conn);
    }
    let pairs = deferred.pairs();
    for folder_id in repo::topo_sort_folder_ids(&pairs) {
        let Some(entry) = deferred.get(&folder_id).cloned() else {
            continue;
        };
        let key = RecordKey::new(RecordKind::Folder, folder_id.as_str());
        let Some(local) = read_local(conn, &key)? else {
            deferred.remove(&folder_id);
            continue;
        };
        let Some(shadow) = get_shadow(conn, &key)? else {
            deferred.remove(&folder_id);
            continue;
        };
        if shadow.absent
            || shadow.version != entry.version
            || has_unsent_change(&key, Some(&local), Some(&shadow))?
        {
            deferred.remove(&folder_id);
            continue;
        }
        if folder_id == entry.parent_id {
            deferred.remove(&folder_id);
            continue;
        }
        let Ok(fid) = repo::parse_id::<shale_core::FolderId>("folder id", &folder_id) else {
            deferred.remove(&folder_id);
            continue;
        };
        let Ok(pid) = repo::parse_id::<shale_core::FolderId>("folder parent", &entry.parent_id)
        else {
            deferred.remove(&folder_id);
            continue;
        };
        if row_exists(conn, "folders", &entry.parent_id)? {
            match repo::validate_folder_parent_tx(conn, Some(fid), Some(pid)) {
                Ok(()) => {
                    conn.execute(
                        "UPDATE folders SET parent_id = ?2 WHERE id = ?1",
                        params![folder_id, entry.parent_id],
                    )?;
                    if let Some(updated) = read_local(conn, &key)? {
                        put_shadow(
                            conn,
                            &key,
                            None,
                            &Shadow {
                                hash: updated.hash,
                                version: entry.version,
                                absent: false,
                            },
                        )?;
                    }
                    deferred.remove(&folder_id);
                }
                Err(StoreError::InvalidInput(_)) => {
                    put_shadow(
                        conn,
                        &key,
                        None,
                        &Shadow {
                            hash: entry.payload_hash,
                            version: entry.version,
                            absent: false,
                        },
                    )?;
                    deferred.remove(&folder_id);
                }
                Err(StoreError::NotFound { .. }) => {}
                Err(err) => return Err(err),
            }
        } else {
            let parent_key = RecordKey::new(RecordKind::Folder, entry.parent_id.as_str());
            let deletions = deletions_of(conn, &parent_key)?;
            if !deletions.is_empty() && is_covered(conn, &deletions, &entry.version)? {
                put_shadow(
                    conn,
                    &key,
                    None,
                    &Shadow {
                        hash: entry.payload_hash,
                        version: entry.version,
                        absent: false,
                    },
                )?;
                deferred.remove(&folder_id);
            }
        }
    }
    deferred.save(conn)
}

/// Stores such records after they were read from the log.
pub(crate) fn complete_records(
    conn: &Connection,
    found: HashMap<RecordKey, (Version, Value)>,
    changes: &mut Changes,
) -> StoreResult<()> {
    let mut still_wanted = wanted_records(conn)?;
    // Folders (parents before children), then presets, then prompts, deterministic on every device.
    still_wanted.sort_by(|a, b| a.key.cmp(&b.key));
    let mut folder_entries: Vec<(String, Option<String>)> = Vec::new();
    let mut folder_wanted: HashMap<String, Wanted> = HashMap::new();
    let mut rest_wanted: Vec<Wanted> = Vec::new();
    for item in still_wanted {
        if item.key.kind == RecordKind::Folder {
            let parent = found
                .get(&item.key)
                .and_then(|(_, payload)| parent_of(payload))
                .map(str::to_owned);
            folder_entries.push((item.key.id.clone(), parent));
            folder_wanted.insert(item.key.id.clone(), item);
        } else {
            rest_wanted.push(item);
        }
    }
    let mut ordered_wanted: Vec<Wanted> = repo::topo_sort_folder_ids(&folder_entries)
        .into_iter()
        .filter_map(|id| folder_wanted.remove(&id))
        .collect();
    ordered_wanted.extend(rest_wanted);
    let mut found = found;
    let mut deferred_folder_parents = DeferredFolderParents::load(conn)?;
    for Wanted { key, version } in ordered_wanted {
        if let Some((read, payload)) = found.remove(&key)
            && read == version
            && read_local(conn, &key)?.is_none()
        {
            write_record(
                conn,
                &key,
                None,
                &payload,
                version.clone(),
                changes,
                &mut Inserted::new(),
            )?;
            if key.kind == RecordKind::Folder {
                let remote_hash = payload_hash(&payload)?;
                note_folder_parent(
                    conn,
                    &mut deferred_folder_parents,
                    &key.id,
                    &payload,
                    version,
                    remote_hash,
                )?;
            }
        }
    }
    resolve_deferred_folder_parents(conn, deferred_folder_parents)
}

/// Stores content of an incomplete conversation that was read from the log.
pub(crate) fn complete_conversation(
    conn: &Connection,
    conversation_id: &str,
    mut found: HashMap<RecordKey, (Version, Value)>,
    changes: &mut Changes,
) -> StoreResult<()> {
    let mut inserted = Inserted::new();
    if is_alive(conn, conversation_id)? {
        let header = RecordKey::new(RecordKind::Conversation, conversation_id);
        let mut order = vec![header];
        order.extend(CONVERSATION_FIELDS.map(|field| RecordKey::new(field, conversation_id)));
        // Parents before children.
        let mut children: HashMap<Option<String>, Vec<RecordKey>> = HashMap::new();
        for (key, (_, payload)) in &found {
            if key.kind == RecordKind::Message {
                let parent = match parent_of(payload) {
                    Some(id) if found.contains_key(&RecordKey::new(RecordKind::Message, id)) => {
                        Some(id.to_owned())
                    }
                    _ => None,
                };
                children.entry(parent).or_default().push(key.clone());
            }
        }
        order.extend(children.remove(&None).unwrap_or_default());
        let mut at = 0;
        while let Some(key) = order.get(at) {
            order.extend(children.remove(&Some(key.id.clone())).unwrap_or_default());
            at += 1;
        }
        keep_branch_choices(
            conn,
            found.iter().map(|(key, (_, payload))| (key.kind, payload)),
        )?;
        for key in order {
            let Some((version, payload)) = found.remove(&key) else {
                continue;
            };
            // The database can have changed while the files were read.
            let is_current = get_shadow(conn, &key)?.is_some_and(|s| s.version == version);
            let conversation = conversation_of(&key, &payload);
            let has_place = conversation
                .map_or(Ok(true), |id| row_exists(conn, "conversations", id))?
                && match (key.kind, parent_of(&payload)) {
                    (RecordKind::Message, Some(parent)) => row_exists(conn, "messages", parent)?,
                    _ => true,
                };
            let is_missing =
                key.kind != RecordKind::Message || !row_exists(conn, "messages", &key.id)?;
            if is_current && has_place && is_missing {
                write_record(
                    conn,
                    &key,
                    conversation,
                    &payload,
                    version,
                    changes,
                    &mut inserted,
                )?;
            }
        }
        advance_active_leaves(conn, &inserted)?;
    }
    reconcile(conn, conversation_id, false, changes)
}

/// Condition for a losing value that the log also contains as a later change.
/// Such a value is an earlier state of its record and was no conflict.
const IS_EARLIER_STATE: &str = "EXISTS (
    SELECT 1 FROM sync_history AS h
    WHERE h.kind = sync_conflicts.kind AND h.id = sync_conflicts.record_id
      AND h.hash = sync_conflicts.hash
      AND (h.hlc, h.file_id) > (sync_conflicts.hlc, sync_conflicts.file_id))";

/// Reports the losing values that were not dealt with yet and makes the visible
/// copies of those that this device wrote. Returns the number of changed records.
pub(crate) fn settle_losers(conn: &Connection, changes: &mut Changes) -> StoreResult<usize> {
    let affected: Vec<String> = conn
        .prepare(
            "SELECT DISTINCT conversation_id FROM sync_conflicts
             WHERE unsettled = 1 AND conversation_id IS NOT NULL",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    conn.execute(
        &format!("DELETE FROM sync_conflicts WHERE unsettled = 1 AND {IS_EARLIER_STATE}"),
        [],
    )?;
    conn.execute("DELETE FROM sync_history", [])?;
    let mut stmt = conn.prepare(
        "SELECT rowid, kind, record_id, file_id, hlc, payload_json, own FROM sync_conflicts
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
            file_id: r.get(3)?,
            hlc: r.get(4)?,
        };
        let payload: Value = repo::parse_json("sync conflict", &r.get::<_, String>(5)?)?;
        pending.push((
            r.get::<_, i64>(0)?,
            key,
            version,
            payload,
            r.get::<_, bool>(6)?,
        ));
    }
    let mut changed = 0;
    for (row, key, version, payload, is_own) in pending {
        let drop_row = || conn.execute("DELETE FROM sync_conflicts WHERE rowid = ?1", params![row]);
        let conversation = conversation_of(&key, &payload);
        if let Some(id) = conversation
            && !row_exists(conn, "conversations", id)?
        {
            // It is either being fetched again or gone.
            if !is_alive(conn, id)? {
                drop_row()?;
            }
            continue;
        }
        if conversation.is_none()
            && read_local(conn, &key)?.is_none()
            && is_covered(conn, &deletions_of(conn, &key)?, &version)?
        {
            // Without this, the copy of an old value would bring back a deleted
            // record.
            drop_row()?;
            continue;
        }
        if is_own
            && key.kind == RecordKind::Message
            && let Some(current) = read_local(conn, &key)?
            && is_unfinished_part(&current.payload, &payload)?
        {
            // Every device now has the cut-off state of a message that is
            // complete here. The next capture sends the complete one.
            write_local(conn, &key, &payload)?;
            drop_row()?;
            changes.note(&key, conversation);
            changed += 1;
            continue;
        }
        let makes_copy = is_own && has_conflict_copies(key.kind);
        if makes_copy
            && key.kind == RecordKind::Message
            && let Some(parent) = parent_of(&payload)
            && !row_exists(conn, "messages", parent)?
        {
            // The parent is still being fetched.
            continue;
        }
        conn.execute(
            "UPDATE sync_conflicts SET unsettled = 0 WHERE rowid = ?1",
            params![row],
        )?;
        if !makes_copy {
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
    // A losing value can have been the only thing that kept a conversation.
    for id in affected {
        reconcile(conn, &id, false, changes)?;
    }
    Ok(changed)
}

/// Applies `segment` in the caller's transaction. Any error must roll it back.
pub(crate) fn apply_segment(
    conn: &Connection,
    segment: &Segment,
    changes: &mut Changes,
) -> StoreResult<ApplyOutcome> {
    let mut profile: SyncProfile = load_profile(conn)?.ok_or(SyncError::NotConfigured)?;
    if is_applied(conn, &segment.file_id)? {
        // Another process sharing this database got here first.
        return Ok(ApplyOutcome::Applied);
    }
    let missing = missing_causes(conn, &segment.causes)?;
    if !missing.is_empty() {
        return Ok(ApplyOutcome::Waiting(missing));
    }
    // The conversation of a change counts as well: if it was just deleted here,
    // that deletion has to be recorded first.
    let mut keys = BTreeSet::new();
    for op in &segment.ops {
        let key = RecordKey::new(op.kind, op.id.clone());
        if let Some(id) = conversation_of(&key, &op.payload) {
            keys.insert(RecordKey::new(RecordKind::Conversation, id));
        }
        keys.insert(key);
    }
    for key in &keys {
        // A finished reply can be continued. The change would be overwritten by it.
        if key.kind == RecordKind::Message
            && repo::message_by_id(conn, &key.id)?.is_some_and(|m| m.status.is_in_progress())
        {
            return Ok(ApplyOutcome::LocalEditsPending);
        }
        let local = read_local(conn, key)?;
        if has_unsent_change(key, local.as_ref(), get_shadow(conn, key)?.as_ref())? {
            return Ok(ApplyOutcome::LocalEditsPending);
        }
    }

    let filled_a_gap = add_file(conn, segment)?;
    let mut merge = Merge {
        conn,
        file_id: &segment.file_id,
        known: Knowledge::of(conn, &segment.causes)?,
        rereading: profile.rereading,
        changes,
        inserted: Vec::new(),
        touched: BTreeMap::new(),
        deferred_folder_parents: DeferredFolderParents::load(conn)?,
    };
    keep_branch_choices(conn, segment.ops.iter().map(|op| (op.kind, &op.payload)))?;
    let mut last_hlc = None;
    for op in &segment.ops {
        // The bounds keep `last_hlc + 1` from ever overflowing.
        if last_hlc.is_some_and(|last| op.hlc <= last) || op.hlc.unsigned_abs() > 1 << 62 {
            return Err(corrupt("changes are out of order"));
        }
        last_hlc = Some(op.hlc);
        merge.apply(op)?;
    }
    let Merge {
        inserted,
        mut touched,
        deferred_folder_parents,
        ..
    } = merge;
    if filled_a_gap {
        // The authors of later files turn out to have known more.
        for key in deleted_keys(conn)? {
            if key.kind == RecordKind::Conversation {
                touched.entry(key.id).or_default();
            } else {
                delete_if_covered(conn, &key, changes)?;
            }
        }
    }
    resolve_deferred_folder_parents(conn, deferred_folder_parents)?;
    for (conversation, just_deleted) in touched {
        reconcile(conn, &conversation, just_deleted, changes)?;
    }
    advance_active_leaves(conn, &inserted)?;
    changes.received += segment.ops.len();
    profile.last_hlc = profile.last_hlc.max(last_hlc.unwrap_or(i64::MIN));
    save_profile(conn, &profile)?;
    Ok(ApplyOutcome::Applied)
}
