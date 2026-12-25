//! What is synced, and how each record maps to local tables.
//!
//! [`RecordKind`] is an allowlist. Provider configs, MCP servers, tool
//! permissions, knowledge folders and every other table stay on the device
//! because no kind can name them.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use shale_core::{
    AppPreferences, AssistantPreset, Attachment, Conversation, ConversationId, Folder,
    FolderContext, FolderId, Message, MessageId, MessageStatus, PresetId, PromptTemplate,
    TextOrigin,
};

use super::PREFERENCES_SETTING_KEY;
use super::state::Version;
use super::vault::sha256_hex;
use crate::error::{StoreError, StoreResult};
use crate::export::redact_private_details;
use crate::repo;

/// Preferences that follow the user. Device-specific ones (fonts, theme,
/// layout, shortcut, tray, active model) and security-relevant ones (tool
/// permissions, embedding endpoint) are deliberately left out.
pub(crate) const SYNCED_PREFERENCES: [&str; 7] = [
    "send_mode",
    "reduced_motion",
    "always_visible_focus_rings",
    "monthly_budget_usd",
    "budget_warning_pct",
    "confirm_over_budget_send",
    "auto_title_mode",
];

/// One independently versioned kind of record.
///
/// Conversation fields are separate records so that, for example, a rename on
/// one device and a pin on another both survive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordKind {
    Folder,
    Preset,
    /// The MCP servers that a deleted preset was limited to. Chats keep the ID of their
    /// preset, so they would otherwise get the tools of every server.
    DeletedPresetServers,
    PromptTemplate,
    Preference,
    Conversation,
    ConversationTitle,
    ConversationPinned,
    ConversationArchived,
    ConversationTags,
    ConversationFolder,
    ConversationPreset,
    /// The copy of the instructions and preset of its folder that a chat keeps.
    ConversationFolderSetup,
    /// Whether a chat must stay on the computer or the local network.
    ConversationLocalOnly,
    Message,
}

/// Fields of a conversation, in the order they are written after its header.
pub(crate) const CONVERSATION_FIELDS: [RecordKind; 8] = [
    RecordKind::ConversationTitle,
    RecordKind::ConversationPinned,
    RecordKind::ConversationArchived,
    RecordKind::ConversationTags,
    RecordKind::ConversationFolder,
    RecordKind::ConversationPreset,
    RecordKind::ConversationFolderSetup,
    RecordKind::ConversationLocalOnly,
];

impl RecordKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Preset => "preset",
            Self::DeletedPresetServers => "deleted_preset_servers",
            Self::PromptTemplate => "prompt_template",
            Self::Preference => "preference",
            Self::Conversation => "conversation",
            Self::ConversationTitle => "conversation_title",
            Self::ConversationPinned => "conversation_pinned",
            Self::ConversationArchived => "conversation_archived",
            Self::ConversationTags => "conversation_tags",
            Self::ConversationFolder => "conversation_folder",
            Self::ConversationPreset => "conversation_preset",
            Self::ConversationFolderSetup => "conversation_folder_setup",
            Self::ConversationLocalOnly => "conversation_local_only",
            Self::Message => "message",
        }
    }

    pub(crate) fn parse(text: &str) -> StoreResult<Self> {
        repo::enum_from_string("sync record kind", text)
    }

    /// Whether a missing local row is sent as a deletion. Conversation fields only
    /// ever disappear together with their conversation. A single message that the
    /// user deleted stays on the other devices, see `docs/SYNC.md`.
    pub(crate) const fn can_be_deleted(self) -> bool {
        matches!(
            self,
            Self::Folder | Self::Preset | Self::PromptTemplate | Self::Conversation
        )
    }

    pub(crate) const fn belongs_to_conversation(self) -> bool {
        matches!(
            self,
            Self::ConversationTitle
                | Self::ConversationPinned
                | Self::ConversationArchived
                | Self::ConversationTags
                | Self::ConversationFolder
                | Self::ConversationPreset
                | Self::ConversationFolderSetup
                | Self::ConversationLocalOnly
                | Self::Message
        )
    }
}

/// Identity of a synced record.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct RecordKey {
    pub(crate) kind: RecordKind,
    pub(crate) id: String,
}

impl RecordKey {
    pub(crate) fn new(kind: RecordKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

/// Current local value of a record.
#[derive(Debug, Clone)]
pub(crate) struct LocalRecord {
    pub(crate) payload: Value,
    pub(crate) hash: String,
    /// Owning conversation of a message or conversation field.
    pub(crate) conversation_id: Option<String>,
    /// Parent of a message.
    pub(crate) parent_id: Option<String>,
}

impl LocalRecord {
    fn new(payload: Value, conversation_id: Option<String>) -> StoreResult<Self> {
        Ok(Self {
            hash: payload_hash(&payload)?,
            payload,
            conversation_id,
            parent_id: None,
        })
    }

    pub(crate) fn message(message: &Message) -> StoreResult<Self> {
        let mut record = Self::new(
            message_payload(message)?,
            Some(message.conversation_id.to_string()),
        )?;
        record.parent_id = message.parent_id.map(|id| id.to_string());
        Ok(record)
    }
}

/// Stands for "no server" in the limit of a deleted preset, where an empty list would mean
/// no limit. It is the ID of no server.
const NO_SERVER: &str = "sync:no-server";

/// The server limits of deleted presets, or `None` if they cannot be read. The engine then
/// offers no tools to the chats of any deleted preset, so they are neither sent nor replaced.
fn deleted_server_limits(conn: &Connection) -> StoreResult<Option<HashMap<PresetId, Vec<String>>>> {
    match repo::deleted_server_limits_tx(conn) {
        Ok(limits) => Ok(Some(limits)),
        Err(StoreError::Sqlite(error)) => Err(error.into()),
        Err(error) => {
            tracing::warn!(error = %error, "the server limits of deleted presets are not synced");
            Ok(None)
        }
    }
}

/// IDs of the deleted presets that had a server limit.
pub(crate) fn limited_deleted_presets(conn: &Connection) -> StoreResult<Vec<String>> {
    let limits = deleted_server_limits(conn)?.unwrap_or_default();
    let mut ids: Vec<String> = limits.keys().map(ToString::to_string).collect();
    ids.sort();
    Ok(ids)
}

/// The same list for the same servers.
fn sorted_servers(mut servers: Vec<String>) -> Vec<String> {
    servers.sort();
    servers.dedup();
    servers
}

/// Adds the limit of a deleted preset. Where one is known already, only the servers in both
/// stay, so that no device gets more than either allowed. Returns whether that differs from
/// `payload`.
fn write_deleted_preset_servers(conn: &Connection, id: &str, payload: &Value) -> StoreResult<bool> {
    let received = sorted_servers(parse_payload(payload)?);
    check(!received.is_empty(), "a server limit without servers")?;
    let id = repo::parse_id::<PresetId>("preset id", id)?;
    let Some(mut limits) = deleted_server_limits(conn)? else {
        return Ok(false);
    };
    let mut servers = received.clone();
    if let Some(known) = limits.get(&id).filter(|known| !known.is_empty()) {
        servers.retain(|server| known.contains(server));
        if servers.is_empty() {
            servers.push(NO_SERVER.to_owned());
        }
    }
    let differs = servers != received;
    limits.insert(id, servers);
    repo::set_deleted_server_limits_tx(conn, &limits)?;
    Ok(differs)
}

pub(crate) fn payload_hash(payload: &Value) -> StoreResult<String> {
    Ok(sha256_hex(&serde_json::to_vec(payload)?))
}

/// The message as other devices may see it: what an export contains, without its
/// sources, which hold names and excerpts of the user's documents.
///
/// `path` of an attachment is then at most the host of a web page or the mark of an MCP
/// server. It has to be sent, because [`Attachment::origin`] knows only from it that the
/// text is from outside and suspends "Always allow".
fn message_payload(message: &Message) -> StoreResult<Value> {
    let mut portable = redact_private_details(message);
    if !portable.citations.is_empty() {
        portable.to_mut().citations.clear();
    }
    Ok(serde_json::to_value(&*portable)?)
}

/// The preset without the address of its provider, which stays on the device. A device
/// that does not know the address matches no provider, so it asks the user to choose one.
fn preset_payload(preset: &AssistantPreset) -> StoreResult<Value> {
    let mut portable = preset.clone();
    if let Some(instance) = &mut portable.default_instance {
        instance.base_url.clear();
    }
    Ok(serde_json::to_value(&portable)?)
}

/// Usage counters are per device and would otherwise turn every use of a
/// template into a change.
fn template_payload(template: &PromptTemplate) -> StoreResult<Value> {
    let mut portable = template.clone();
    portable.use_count = 0;
    portable.updated_at = 0;
    Ok(serde_json::to_value(&portable)?)
}

/// The preferences that can be read. The replacement value of one that cannot must
/// not reach the other devices.
fn preferences_map(conn: &Connection) -> StoreResult<Map<String, Value>> {
    let Some(raw) = repo::get_setting_tx(conn, PREFERENCES_SETTING_KEY)? else {
        return into_map(&AppPreferences::for_new_profile());
    };
    let decoded = AppPreferences::decode_stored(&raw);
    let mut map = into_map(&decoded.preferences)?;
    map.retain(|name, _| !decoded.unreadable_fields.contains(name));
    Ok(map)
}

/// Writes one received preference. All others stay as they are stored, also those
/// that cannot be read.
fn write_preference(conn: &Connection, id: &str, payload: &Value) -> StoreResult<()> {
    let single = Map::from_iter([(id.to_owned(), payload.clone())]);
    let mut preferences: AppPreferences = parse_payload(&Value::Object(single))?;
    preferences.sanitize();
    let Some(value) = into_map(&preferences)?.remove(id) else {
        return Ok(());
    };
    let mut stored = match repo::get_setting_tx(conn, PREFERENCES_SETTING_KEY)? {
        Some(raw) => match serde_json::from_str(&raw) {
            Ok(Value::Object(stored)) => stored,
            // Nothing in it can be read, so there is no place for the value.
            _ => return Ok(()),
        },
        None => into_map(&AppPreferences::for_new_profile())?,
    };
    stored.insert(id.to_owned(), value);
    repo::set_setting_tx(
        conn,
        PREFERENCES_SETTING_KEY,
        &serde_json::to_string(&stored)?,
    )
}

/// Called when preferences that could not be fully read are replaced. The values that
/// took the place of `unreadable` ones are no change by the user, so they are not sent.
pub(crate) fn accept_reset_preferences(
    conn: &Connection,
    unreadable: &[String],
    reset: &AppPreferences,
    saved: &AppPreferences,
) -> StoreResult<()> {
    let (reset, saved) = (into_map(reset)?, into_map(saved)?);
    for name in SYNCED_PREFERENCES {
        if let (Some(before), Some(after)) = (reset.get(name), saved.get(name))
            && before == after
            && unreadable.iter().any(|field| field == name)
        {
            conn.execute(
                "UPDATE sync_records SET hash = ?3 WHERE kind = ?1 AND id = ?2",
                params![RecordKind::Preference.as_str(), name, payload_hash(after)?],
            )?;
        }
    }
    Ok(())
}

fn into_map(preferences: &AppPreferences) -> StoreResult<Map<String, Value>> {
    match serde_json::to_value(preferences)? {
        Value::Object(map) => Ok(map),
        _ => Err(StoreError::corrupt("preferences", "not an object")),
    }
}

/// True for a value every device starts with. Such values are not announced
/// until they change, so a fresh device never overrides a customised one.
pub(crate) fn is_initial_value(key: &RecordKey, payload: &Value) -> StoreResult<bool> {
    Ok(match key.kind {
        RecordKind::ConversationTitle => payload.as_str() == Some(""),
        RecordKind::ConversationPinned
        | RecordKind::ConversationArchived
        | RecordKind::ConversationLocalOnly => payload.as_bool() == Some(false),
        RecordKind::ConversationTags => payload.as_array().is_some_and(Vec::is_empty),
        RecordKind::ConversationFolder
        | RecordKind::ConversationPreset
        | RecordKind::ConversationFolderSetup => payload.is_null(),
        RecordKind::Preference => {
            into_map(&AppPreferences::default())?.get(&key.id) == Some(payload)
                || into_map(&AppPreferences::for_new_profile())?.get(&key.id) == Some(payload)
        }
        _ => false,
    })
}

/// True if `payload` is an unmodified built-in, which needs no conflict copy.
pub(crate) fn is_pristine_builtin(key: &RecordKey, payload: &Value) -> StoreResult<bool> {
    match key.kind {
        RecordKind::Preset => {
            for preset in shale_core::builtin_presets() {
                if preset.id.to_string() == key.id {
                    return Ok(preset_payload(&preset)? == *payload);
                }
            }
        }
        RecordKind::PromptTemplate => {
            for template in shale_core::builtin_prompt_templates() {
                if template.id == key.id {
                    return Ok(template_payload(&template)? == *payload);
                }
            }
        }
        _ => {}
    }
    Ok(false)
}

/// Reads the current local value, or `None` if the row does not exist or is a
/// message that is still being generated.
pub(crate) fn read_local(conn: &Connection, key: &RecordKey) -> StoreResult<Option<LocalRecord>> {
    let id = key.id.as_str();
    let conversation_field = |column: &str| -> StoreResult<Option<Value>> {
        let sql = format!("SELECT {column} FROM conversations WHERE id = ?1");
        Ok(conn
            .prepare_cached(&sql)?
            .query_row(params![id], |r| {
                Ok(match r.get_ref(0)? {
                    rusqlite::types::ValueRef::Integer(n) => json!(n),
                    rusqlite::types::ValueRef::Text(_) => json!(r.get::<_, String>(0)?),
                    _ => Value::Null,
                })
            })
            .optional()?)
    };
    let payload = match key.kind {
        RecordKind::Folder => conn
            .prepare_cached(
                "SELECT name, sort_order, parent_id, instructions, default_preset_id FROM folders WHERE id = ?1",
            )?
            .query_row(params![id], |r| {
                Ok(json!({
                    "name": r.get::<_, String>(0)?,
                    "sort_order": r.get::<_, i32>(1)?,
                    "parent_id": r.get::<_, Option<String>>(2)?,
                    "instructions": r.get::<_, Option<String>>(3)?,
                    "default_preset_id": r.get::<_, Option<String>>(4)?,
                }))
            })
            .optional()?,
        RecordKind::Preset => conn
            .prepare_cached("SELECT data_json FROM presets WHERE id = ?1")?
            .query_row(params![id], |r| r.get::<_, String>(0))
            .optional()?
            .map(|raw| preset_payload(&repo::parse_json("preset", &raw)?))
            .transpose()?,
        RecordKind::DeletedPresetServers => {
            let id = repo::parse_id::<PresetId>("preset id", id)?;
            deleted_server_limits(conn)?
                .and_then(|mut limits| limits.remove(&id))
                .filter(|servers| !servers.is_empty())
                .map(|servers| json!(sorted_servers(servers)))
        }
        RecordKind::PromptTemplate => repo::prompt_template_by_id(conn, id)?
            .map(|template| template_payload(&template))
            .transpose()?,
        RecordKind::Preference => preferences_map(conn)?.remove(id),
        RecordKind::Conversation => conversation_field("created_at")?,
        RecordKind::ConversationTitle => conversation_field("title")?,
        RecordKind::ConversationPinned => {
            conversation_field("pinned")?.map(|v| json!(v.as_i64() != Some(0)))
        }
        RecordKind::ConversationArchived => {
            conversation_field("archived")?.map(|v| json!(v.as_i64() != Some(0)))
        }
        RecordKind::ConversationTags => match conversation_field("tags_json")? {
            Some(Value::String(raw)) => serde_json::from_str::<Vec<String>>(&raw)
                .ok()
                .map(|tags| json!(shale_core::normalize_tags(tags))),
            _ => None,
        },
        RecordKind::ConversationFolder => conversation_field("folder_id")?,
        RecordKind::ConversationPreset => conversation_field("preset_id")?,
        // Text that cannot be read counts as missing, so it is neither sent nor replaced.
        RecordKind::ConversationFolderSetup => match conversation_field("folder_context_json")? {
            Some(Value::String(raw)) => serde_json::from_str::<FolderContext>(&raw)
                .ok()
                .map(serde_json::to_value)
                .transpose()?,
            other => other,
        },
        RecordKind::ConversationLocalOnly => match conversation_field("params_json")? {
            Some(Value::String(raw)) => Some(json!(repo::keeps_chat_local(&raw))),
            other => other.map(|_| json!(false)),
        },
        RecordKind::Message => {
            return repo::message_by_id(conn, id)?
                .filter(|m| !m.status.is_in_progress())
                .map(|m| LocalRecord::message(&m))
                .transpose();
        }
    };
    let conversation_id = key.kind.belongs_to_conversation().then(|| key.id.clone());
    payload
        .map(|payload| LocalRecord::new(payload, conversation_id))
        .transpose()
}

/// Deletes the local row behind a deletable record.
pub(crate) fn delete_local(conn: &Connection, key: &RecordKey) -> StoreResult<()> {
    let sql = match key.kind {
        RecordKind::Folder => "DELETE FROM folders WHERE id = ?1",
        RecordKind::Preset => "DELETE FROM presets WHERE id = ?1",
        RecordKind::PromptTemplate => "DELETE FROM prompt_templates WHERE id = ?1",
        RecordKind::Conversation => "DELETE FROM conversations WHERE id = ?1",
        _ => return Ok(()),
    };
    if key.kind == RecordKind::Conversation {
        let conversation = repo::parse_id::<ConversationId>("conversation id", &key.id)?;
        repo::delete_composer_draft_tx(conn, Some(conversation))?;
    }
    if key.kind == RecordKind::Preset {
        // Chats that use it keep its limit, as after a deletion by the user.
        repo::remember_server_limit_tx(conn, repo::parse_id::<PresetId>("preset id", &key.id)?)?;
    }
    conn.execute(sql, params![key.id])?;
    Ok(())
}

fn parse_payload<T: serde::de::DeserializeOwned>(payload: &Value) -> StoreResult<T> {
    serde_json::from_value(payload.clone()).map_err(|e| StoreError::corrupt("sync record", e))
}

fn check(condition: bool, reason: &str) -> StoreResult<()> {
    if condition {
        Ok(())
    } else {
        Err(StoreError::corrupt("sync record", reason))
    }
}

pub(crate) fn row_exists(conn: &Connection, table: &str, id: &str) -> StoreResult<bool> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id = ?1)");
    Ok(conn.query_row(&sql, params![id], |r| r.get(0))?)
}

/// Writes a remote value to the local tables.
///
/// Returns `true` when the stored value had to differ from `payload` (a folder
/// that no longer exists, a taken command name). The next capture then sends
/// the adjusted value back so that every device agrees.
pub(crate) fn write_local(
    conn: &Connection,
    key: &RecordKey,
    payload: &Value,
) -> StoreResult<bool> {
    let id = key.id.as_str();
    let set_field = |column: &str, value: &dyn rusqlite::ToSql| -> StoreResult<()> {
        let sql = format!("UPDATE conversations SET {column} = ?2 WHERE id = ?1");
        conn.execute(&sql, params![id, value])?;
        Ok(())
    };
    match key.kind {
        RecordKind::Folder => {
            #[derive(Deserialize)]
            struct FolderPayload {
                name: String,
                sort_order: i32,
                #[serde(default)]
                parent_id: Option<FolderId>,
                #[serde(default)]
                instructions: Option<String>,
                #[serde(default)]
                default_preset_id: Option<PresetId>,
            }
            let parsed: FolderPayload = parse_payload(payload)?;
            let folder_id = repo::parse_id::<FolderId>("folder id", id)?;
            let parent_outcome = match parsed.parent_id {
                Some(parent_id) => {
                    match repo::validate_folder_parent_tx(conn, Some(folder_id), Some(parent_id)) {
                        Ok(()) => (Some(parent_id), false),
                        Err(StoreError::InvalidInput(_)) => (None, true),
                        Err(StoreError::NotFound { .. }) => (None, false),
                        Err(err) => return Err(err),
                    }
                }
                None => (None, false),
            };
            let (resolved_parent, adjusted) = parent_outcome;
            let folder = Folder {
                id: folder_id,
                name: parsed.name,
                sort_order: parsed.sort_order,
                parent_id: resolved_parent,
                instructions: parsed.instructions,
                default_preset_id: parsed.default_preset_id,
            };
            conn.execute(
                "INSERT INTO folders (id, name, sort_order, parent_id, instructions, default_preset_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     name = excluded.name, sort_order = excluded.sort_order,
                     parent_id = excluded.parent_id,
                     instructions = excluded.instructions,
                     default_preset_id = excluded.default_preset_id",
                params![
                    folder.id.to_string(),
                    folder.name,
                    folder.sort_order,
                    folder.parent_id.map(|id| id.to_string()),
                    folder.instructions,
                    folder.default_preset_id.map(|id| id.to_string())
                ],
            )?;
            return Ok(adjusted);
        }
        RecordKind::Preset => {
            let mut preset: AssistantPreset = parse_payload(payload)?;
            check(preset.id.to_string() == id, "preset id mismatch")?;
            keep_provider_address(conn, &mut preset)?;
            let order = repo::next_sort(conn, "presets")?;
            repo::upsert_preset_tx(conn, &preset, order)?;
        }
        RecordKind::DeletedPresetServers => {
            return write_deleted_preset_servers(conn, id, payload);
        }
        RecordKind::PromptTemplate => return write_template(conn, id, payload),
        RecordKind::Preference => {
            write_preference(conn, id, payload)?;
        }
        RecordKind::Conversation => {
            if !row_exists(conn, "conversations", id)? {
                let created_at =
                    repo::from_micros("conversation created_at", parse_payload(payload)?)?;
                let mut conversation = Conversation::new("");
                conversation.id = repo::parse_id::<ConversationId>("conversation id", id)?;
                conversation.created_at = created_at;
                conversation.updated_at = created_at;
                repo::insert_conversation_tx(conn, &conversation)?;
            }
        }
        RecordKind::ConversationTitle => {
            // Nobody knows here how the title was made, so none is replaced later.
            set_field("title_source", &rusqlite::types::Null)?;
            set_field("title", &parse_payload::<String>(payload)?)?;
        }
        RecordKind::ConversationPinned => {
            set_field("pinned", &parse_payload::<bool>(payload)?)?;
        }
        RecordKind::ConversationArchived => {
            set_field("archived", &parse_payload::<bool>(payload)?)?;
        }
        RecordKind::ConversationTags => {
            if row_exists(conn, "conversations", id)? {
                let conv_id = repo::parse_id::<ConversationId>("conversation id", id)?;
                let tags: Vec<String> = parse_payload(payload)?;
                let _ = repo::set_conversation_tags_tx(conn, conv_id, &tags)?;
            }
        }
        RecordKind::ConversationFolder => {
            let folder = parse_payload::<Option<FolderId>>(payload)?.map(|f| f.to_string());
            let missing = match &folder {
                Some(folder) => !row_exists(conn, "folders", folder)?,
                None => false,
            };
            set_field("folder_id", &folder.filter(|_| !missing))?;
            return Ok(missing);
        }
        RecordKind::ConversationPreset => {
            let preset = parse_payload::<Option<PresetId>>(payload)?.map(|p| p.to_string());
            set_field("preset_id", &preset)?;
        }
        RecordKind::ConversationFolderSetup => {
            let setup = parse_payload::<Option<FolderContext>>(payload)?;
            // `None` also stands for text that cannot be read, which stays.
            if read_local(conn, key)?.is_some() {
                let setup = setup.as_ref().map(serde_json::to_string).transpose()?;
                set_field("folder_context_json", &setup)?;
            }
        }
        RecordKind::ConversationLocalOnly => {
            write_local_only(conn, key, parse_payload(payload)?)?;
        }
        RecordKind::Message => write_message(conn, id, payload)?,
    }
    Ok(false)
}

/// Takes over whether a chat must stay local. Its other parameters are not synced.
fn write_local_only(conn: &Connection, key: &RecordKey, local_only: bool) -> StoreResult<()> {
    if read_local(conn, key)?.is_none_or(|here| here.payload.as_bool() == Some(local_only)) {
        return Ok(());
    }
    let id = repo::parse_id::<ConversationId>("conversation id", &key.id)?;
    repo::set_local_only_tx(conn, id, local_only)
}

/// Keeps the address that this device has for the provider of a preset.
fn keep_provider_address(conn: &Connection, preset: &mut AssistantPreset) -> StoreResult<()> {
    let Some(incoming) = &mut preset.default_instance else {
        return Ok(());
    };
    incoming.base_url.clear();
    let stored: Option<String> = conn
        .prepare_cached("SELECT data_json FROM presets WHERE id = ?1")?
        .query_row(params![preset.id.to_string()], |r| r.get(0))
        .optional()?;
    if let Some(raw) = stored
        && let Some(known) = repo::parse_json::<AssistantPreset>("preset", &raw)?.default_instance
        && known.provider_id == incoming.provider_id
    {
        *incoming = known;
    }
    Ok(())
}

fn write_message(conn: &Connection, id: &str, payload: &Value) -> StoreResult<()> {
    let mut message: Message = parse_payload(payload)?;
    check(message.id.to_string() == id, "message id mismatch")?;
    check(!message.status.is_in_progress(), "message is unfinished")?;
    let existing = repo::message_by_id(conn, id)?;
    let known = existing.as_ref().map_or(&[][..], |m| &m.attachments);
    take_over_origins(known, &mut message);
    match existing {
        Some(existing) => {
            check(
                existing.conversation_id == message.conversation_id
                    && existing.parent_id == message.parent_id
                    && existing.role == message.role,
                "message moved within its conversation",
            )?;
            keep_local_details(&existing, &mut message);
            repo::update_message_tx(conn, &message)?;
            if existing.usage == message.usage {
                repo::mark_received_usage_counted_tx(conn, id)
            } else {
                // Otherwise a later save here would count what was spent elsewhere.
                repo::mark_message_usage_counted_tx(conn, message.id)
            }
        }
        None => {
            message.citations.clear();
            if let Some(parent) = message.parent_id {
                repo::validate_parent_in_conversation(
                    conn,
                    message.conversation_id,
                    message.id,
                    parent,
                )?;
            }
            repo::insert_message_without_spend_tx(conn, &message)?;
            repo::raise_updated_at(conn, message.conversation_id, message.created_at)
        }
    }
}

/// Keeps what only this device knows about a reply, and what must never get lost.
fn keep_local_details(existing: &Message, incoming: &mut Message) {
    incoming.citations.clone_from(&existing.citations);
    // Says which server can read the reasoning, so it is right only for the same one.
    incoming.reasoning_origin = existing.reasoning_origin.clone().filter(|_| {
        existing.reasoning == incoming.reasoning && existing.tool_calls == incoming.tool_calls
    });
    incoming.pricing = incoming.pricing.or(existing.pricing);
    if incoming.fallback_from_model.is_none()
        && existing.provider_id == incoming.provider_id
        && existing.model_id == incoming.model_id
    {
        incoming
            .fallback_from_model
            .clone_from(&existing.fallback_from_model);
    }
    for origin in existing.outside_origins.iter().flatten() {
        incoming.add_outside_origin(*origin);
    }
}

/// Takes over where received attachments came from. `known` are the attachments that the
/// message has here, for a mark that is missing in the received ones. A mark that this
/// version cannot read, for example of a newer one, counts as text from outside.
fn take_over_origins(known: &[Attachment], incoming: &mut Message) {
    let mut has_unknown_origin = false;
    for attachment in &mut incoming.attachments {
        if attachment.path.is_none() {
            attachment.path = known
                .iter()
                .find(|a| a.id == attachment.id)
                .and_then(Attachment::redacted_path);
        }
        has_unknown_origin |= attachment.path.is_some() && attachment.redacted_path().is_none();
        attachment.redact_source();
        attachment.blob_sha256 = None;
    }
    if has_unknown_origin {
        incoming.add_outside_origin(TextOrigin::Other);
    }
}

/// Whether `part` is an unfinished state of the finished message `whole`, so
/// that dropping it loses nothing. A backup made while a reply is written holds
/// such a state.
pub(crate) fn is_unfinished_part(part: &Value, whole: &Value) -> StoreResult<bool> {
    let part: Message = parse_payload(part)?;
    let whole: Message = parse_payload(whole)?;
    let starts_with = |whole: &Option<String>, part: &Option<String>| {
        whole
            .as_deref()
            .unwrap_or_default()
            .starts_with(part.as_deref().unwrap_or_default())
    };
    Ok(part.status != MessageStatus::Complete
        && whole.status == MessageStatus::Complete
        && whole.content.starts_with(&part.content)
        && starts_with(&whole.reasoning, &part.reasoning)
        && part.tool_calls.iter().all(|call| {
            whole
                .tool_calls
                .iter()
                .any(|w| w.id == call.id && (call.output.is_none() || call.output == w.output))
        })
        && part
            .attachments
            .iter()
            .all(|a| whole.attachments.iter().any(|w| w.id == a.id)))
}

/// Appends a short suffix derived from `seed`, so every device picks the same one.
fn suffixed_command(command: &str, seed: &str) -> String {
    format!("{command}-{}", &sha256_hex(seed.as_bytes())[..6])
}

/// Command names are unique locally, but two devices can create the same one
/// independently. The template with the greater id is renamed on all of them.
fn write_template(conn: &Connection, id: &str, payload: &Value) -> StoreResult<bool> {
    let mut template: PromptTemplate = parse_payload(payload)?;
    check(template.id == id, "prompt template id mismatch")?;
    template
        .validate()
        .map_err(|e| StoreError::corrupt("sync record", e))?;
    if let Some(current) = repo::prompt_template_by_id(conn, id)? {
        template.use_count = current.use_count;
    }
    let holder: Option<String> = conn
        .query_row(
            "SELECT id FROM prompt_templates WHERE slug = ?1 AND id != ?2",
            params![template.slug().trim().to_ascii_lowercase(), id],
            |r| r.get(0),
        )
        .optional()?;
    let mut renamed = false;
    if let Some(holder) = holder {
        if holder.as_str() > id {
            if let Some(mut other) = repo::prompt_template_by_id(conn, &holder)? {
                other.command = suffixed_command(&other.command, &other.id);
                repo::upsert_prompt_template_tx(conn, &other)?;
            }
        } else {
            template.command = suffixed_command(&template.command, id);
            renamed = true;
        }
    }
    repo::upsert_prompt_template_tx(conn, &template)?;
    Ok(renamed)
}

/// Whether a losing value of this kind is also kept as a visible copy. The other
/// kinds have no room for a second value, so theirs stays in `sync_conflicts`.
pub(crate) const fn has_conflict_copies(kind: RecordKind) -> bool {
    matches!(
        kind,
        RecordKind::Message | RecordKind::Preset | RecordKind::PromptTemplate
    )
}

fn conflict_copy_uuid(key: &RecordKey, version: &Version) -> StoreResult<uuid::Uuid> {
    let Version { hlc, file_id } = version;
    let seed = format!("{}|{}|{file_id}|{hlc}", key.kind.as_str(), key.id);
    let id = uuid::Uuid::parse_str(&sha256_hex(seed.as_bytes())[..32])
        .map_err(|e| StoreError::corrupt("conflict copy id", e))?;
    // The copy of an imported message must stay marked as imported.
    Ok(MessageId::from_uuid(id).to_foreign().as_uuid())
}

/// Identity of the copy of a losing value. It depends only on that value, so a
/// copy that was already made, and perhaps deleted since, is recognised.
pub(crate) fn conflict_copy_key(key: &RecordKey, version: &Version) -> StoreResult<RecordKey> {
    let id = conflict_copy_uuid(key, version)?.to_string();
    Ok(RecordKey::new(
        key.kind,
        match key.kind {
            RecordKind::PromptTemplate => format!("conflict:{id}"),
            _ => id,
        },
    ))
}

/// Stores the losing side of a concurrent edit as a new, ordinary record.
///
/// Only the device that authored the losing value calls this, so exactly one
/// copy is made and then synced like anything else.
pub(crate) fn save_conflict_copy(
    conn: &Connection,
    key: &RecordKey,
    payload: &Value,
    version: &Version,
) -> StoreResult<()> {
    match key.kind {
        RecordKind::Message => {
            let mut message: Message = parse_payload(payload)?;
            message.id = MessageId::from_uuid(conflict_copy_uuid(key, version)?);
            // The original already accounts for this spend.
            message.usage = None;
            message.latency = None;
            message.pricing = None;
            message.citations.clear();
            for attachment in &mut message.attachments {
                attachment.blob_sha256 = None;
            }
            repo::keep_branch_choices_before_insert_tx(conn, [&message])?;
            repo::insert_message_without_spend_tx(conn, &message)?;
        }
        RecordKind::Preset => {
            let mut preset: AssistantPreset = parse_payload(payload)?;
            preset.id = PresetId::from_uuid(conflict_copy_uuid(key, version)?);
            preset.name = format!("{} (conflict copy)", preset.name);
            preset.hotkey_slot = None;
            let order = repo::next_sort(conn, "presets")?;
            repo::upsert_preset_tx(conn, &preset, order)?;
        }
        RecordKind::PromptTemplate => {
            let mut template: PromptTemplate = parse_payload(payload)?;
            template.id = conflict_copy_key(key, version)?.id;
            template.title = format!("{} (conflict copy)", template.title);
            template.command = suffixed_command(&template.command, &template.id);
            template.is_builtin = false;
            repo::upsert_prompt_template_tx(conn, &template)?;
        }
        _ => {}
    }
    Ok(())
}
