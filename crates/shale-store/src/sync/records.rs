//! What is synced, and how each record maps to local tables.
//!
//! [`RecordKind`] is an allowlist. Provider configs, MCP servers, tool
//! permissions, knowledge folders and every other table stay on the device
//! because no kind can name them.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use shale_core::{
    AppPreferences, AssistantPreset, Attachment, Conversation, ConversationId, Folder, FolderId,
    Message, MessageId, MessageStatus, PresetId, PromptTemplate,
};

use super::PREFERENCES_SETTING_KEY;
use super::state::Version;
use super::vault::sha256_hex;
use crate::error::{StoreError, StoreResult};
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
    PromptTemplate,
    Preference,
    Conversation,
    ConversationTitle,
    ConversationPinned,
    ConversationFolder,
    ConversationPreset,
    Message,
}

/// Fields of a conversation, in the order they are written after its header.
pub(crate) const CONVERSATION_FIELDS: [RecordKind; 4] = [
    RecordKind::ConversationTitle,
    RecordKind::ConversationPinned,
    RecordKind::ConversationFolder,
    RecordKind::ConversationPreset,
];

impl RecordKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Preset => "preset",
            Self::PromptTemplate => "prompt_template",
            Self::Preference => "preference",
            Self::Conversation => "conversation",
            Self::ConversationTitle => "conversation_title",
            Self::ConversationPinned => "conversation_pinned",
            Self::ConversationFolder => "conversation_folder",
            Self::ConversationPreset => "conversation_preset",
            Self::Message => "message",
        }
    }

    pub(crate) fn parse(text: &str) -> StoreResult<Self> {
        repo::enum_from_string("sync record kind", text)
    }

    /// Whether a missing local row means the user deleted it. Messages and
    /// conversation fields only ever disappear together with their conversation.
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
                | Self::ConversationFolder
                | Self::ConversationPreset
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

pub(crate) fn payload_hash(payload: &Value) -> StoreResult<String> {
    Ok(sha256_hex(&serde_json::to_vec(payload)?))
}

/// Returns `scheme://host[:port]` of a web address, or `None` for anything else.
fn web_origin(source: &str) -> Option<String> {
    let (scheme, rest) = source.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// Removes everything that says where an attachment came from.
///
/// A local path means nothing on another device and reveals the user's
/// directory layout. The name of an attached web page repeats the path of its
/// address, which can be a secret link. Only `path` tells such a name from an
/// ordinary one, so the receiver could not filter it any more.
fn strip_source(attachment: &mut Attachment) {
    if attachment.path.as_deref().and_then(web_origin).is_some()
        && let Some((host, _)) = attachment.name.split_once('/')
    {
        attachment.name = format!("{host}/\u{2026}");
    }
    attachment.path = None;
}

/// The message as other devices may see it. See [`strip_source`].
fn message_payload(message: &Message) -> StoreResult<Value> {
    if message.attachments.iter().all(|a| a.path.is_none()) {
        return Ok(serde_json::to_value(message)?);
    }
    let mut stripped = message.clone();
    stripped.attachments.iter_mut().for_each(strip_source);
    Ok(serde_json::to_value(&stripped)?)
}

fn preset_payload(preset: &AssistantPreset) -> StoreResult<Value> {
    Ok(serde_json::to_value(preset)?)
}

/// Usage counters are per device and would otherwise turn every use of a
/// template into a change.
fn template_payload(template: &PromptTemplate) -> StoreResult<Value> {
    let mut portable = template.clone();
    portable.use_count = 0;
    portable.updated_at = 0;
    Ok(serde_json::to_value(&portable)?)
}

fn preferences_map(conn: &Connection) -> StoreResult<Map<String, Value>> {
    let preferences = match repo::get_setting_tx(conn, PREFERENCES_SETTING_KEY)? {
        Some(raw) => repo::parse_json::<AppPreferences>("preferences", &raw)?,
        None => AppPreferences::default(),
    };
    into_map(&preferences)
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
        RecordKind::ConversationPinned => payload.as_bool() == Some(false),
        RecordKind::ConversationFolder | RecordKind::ConversationPreset => payload.is_null(),
        RecordKind::Preference => {
            into_map(&AppPreferences::default())?.get(&key.id) == Some(payload)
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
            .prepare_cached("SELECT name, sort_order FROM folders WHERE id = ?1")?
            .query_row(params![id], |r| {
                Ok(json!({"name": r.get::<_, String>(0)?, "sort_order": r.get::<_, i32>(1)?}))
            })
            .optional()?,
        RecordKind::Preset => conn
            .prepare_cached("SELECT data_json FROM presets WHERE id = ?1")?
            .query_row(params![id], |r| r.get::<_, String>(0))
            .optional()?
            .map(|raw| preset_payload(&repo::parse_json("preset", &raw)?))
            .transpose()?,
        RecordKind::PromptTemplate => repo::prompt_template_by_id(conn, id)?
            .map(|template| template_payload(&template))
            .transpose()?,
        RecordKind::Preference => preferences_map(conn)?.remove(id),
        RecordKind::Conversation => conversation_field("created_at")?,
        RecordKind::ConversationTitle => conversation_field("title")?,
        RecordKind::ConversationPinned => {
            conversation_field("pinned")?.map(|v| json!(v.as_i64() != Some(0)))
        }
        RecordKind::ConversationFolder => conversation_field("folder_id")?,
        RecordKind::ConversationPreset => conversation_field("preset_id")?,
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

fn row_exists(conn: &Connection, table: &str, id: &str) -> StoreResult<bool> {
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
            }
            let parsed: FolderPayload = parse_payload(payload)?;
            let folder = Folder {
                id: repo::parse_id::<FolderId>("folder id", id)?,
                name: parsed.name,
                sort_order: parsed.sort_order,
            };
            conn.execute(
                "INSERT INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, sort_order = excluded.sort_order",
                params![folder.id.to_string(), folder.name, folder.sort_order],
            )?;
        }
        RecordKind::Preset => {
            let preset: AssistantPreset = parse_payload(payload)?;
            check(preset.id.to_string() == id, "preset id mismatch")?;
            let order = repo::next_sort(conn, "presets")?;
            repo::upsert_preset_tx(conn, &preset, order)?;
        }
        RecordKind::PromptTemplate => return write_template(conn, id, payload),
        RecordKind::Preference => {
            let mut map = preferences_map(conn)?;
            map.insert(id.to_owned(), payload.clone());
            let mut preferences: AppPreferences = parse_payload(&Value::Object(map))?;
            preferences.sanitize();
            repo::set_setting_tx(
                conn,
                PREFERENCES_SETTING_KEY,
                &serde_json::to_string(&preferences)?,
            )?;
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
            set_field("title", &parse_payload::<String>(payload)?)?;
        }
        RecordKind::ConversationPinned => {
            set_field("pinned", &parse_payload::<bool>(payload)?)?;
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
        RecordKind::Message => write_message(conn, id, payload)?,
    }
    Ok(false)
}

fn write_message(conn: &Connection, id: &str, payload: &Value) -> StoreResult<()> {
    let mut message: Message = parse_payload(payload)?;
    check(message.id.to_string() == id, "message id mismatch")?;
    check(!message.status.is_in_progress(), "message is unfinished")?;
    match repo::message_by_id(conn, id)? {
        Some(existing) => {
            check(
                existing.conversation_id == message.conversation_id
                    && existing.parent_id == message.parent_id
                    && existing.role == message.role,
                "message moved within its conversation",
            )?;
            keep_web_origins(&existing.attachments, &mut message.attachments);
            repo::update_message_tx(conn, &message)
        }
        None => {
            message.attachments.iter_mut().for_each(strip_source);
            if let Some(parent) = message.parent_id {
                repo::validate_parent_in_conversation(
                    conn,
                    message.conversation_id,
                    message.id,
                    parent,
                )?;
            }
            repo::insert_message_tx(conn, &message)?;
            repo::bump_updated_at(conn, message.conversation_id, message.created_at)
        }
    }
}

/// Keeps what this device knows about the site an attached page came from.
/// Local paths and full addresses are not written again.
fn keep_web_origins(existing: &[Attachment], incoming: &mut [Attachment]) {
    for attachment in incoming {
        attachment.path = existing
            .iter()
            .find(|a| a.id == attachment.id)
            .and_then(|a| web_origin(a.path.as_deref()?));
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
    let Version { hlc, device_id } = version;
    let seed = format!("{}|{}|{device_id}|{hlc}", key.kind.as_str(), key.id);
    uuid::Uuid::parse_str(&sha256_hex(seed.as_bytes())[..32])
        .map_err(|e| StoreError::corrupt("conflict copy id", e))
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
            repo::insert_message_tx(conn, &message)?;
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
