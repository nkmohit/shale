//! Loads everything except chats and Arena runs through one connection, so that an export
//! sees one state of the database and an import sees its own transaction.

use rusqlite::{Connection, Row};
use serde::de::DeserializeOwned;
use shale_core::library::{LibraryKnowledgeFolder, clean_name};
use shale_core::{AppPreferences, AssistantPreset, Folder, McpTransport, PromptTemplate};

use crate::db::PREFERENCES_SETTING_KEY;
use crate::error::StoreResult;
use crate::importers::quoted_title;
use crate::repo::{
    decode_prompt_template_row, enum_from_string, get_setting_tx, is_damaged_row, readable_start,
};

use super::format::{LibraryProvider, LibraryServer};
use super::portable::MAX_NAME_LENGTH;

pub(super) struct LibraryRows {
    pub(super) folders: Vec<Folder>,
    /// With the transport as it is stored, which never contains values of variables.
    pub(super) servers: Vec<LibraryServer>,
    pub(super) presets: Vec<AssistantPreset>,
    pub(super) prompts: Vec<PromptTemplate>,
    pub(super) providers: Vec<LibraryProvider>,
    pub(super) knowledge_folders: Vec<LibraryKnowledgeFolder>,
    /// The defaults if none are saved, or `None` if the saved ones cannot be read.
    pub(super) preferences: Option<AppPreferences>,
    /// Names of the rows that could not be read.
    pub(super) unreadable: Vec<String>,
}

impl LibraryRows {
    pub(super) fn load(conn: &Connection) -> StoreResult<Self> {
        let mut unreadable = Vec::new();
        let folders = crate::repo::topo_sort_folders(load_readable(
            conn,
            "SELECT id, name, sort_order, parent_id, instructions, default_preset_id FROM folders
             ORDER BY sort_order, name, id",
            ("Folder", 1),
            &mut unreadable,
            |row| {
                Ok(Folder {
                    id: parse_text(&row.get::<_, String>(0)?)?,
                    name: row.get(1)?,
                    sort_order: row.get(2)?,
                    parent_id: row
                        .get::<_, Option<String>>(3)?
                        .map(|id| parse_text(&id))
                        .transpose()?,
                    instructions: row.get(4)?,
                    default_preset_id: row
                        .get::<_, Option<String>>(5)?
                        .map(|id| parse_text(&id))
                        .transpose()?,
                })
            },
        )?);
        let servers = load_readable(
            conn,
            "SELECT id, name, transport_json, tool_timeout_secs FROM mcp_servers
             ORDER BY sort_order, name, id",
            ("MCP server", 1),
            &mut unreadable,
            |row| {
                Ok(LibraryServer {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    transport: serde_json::from_str::<McpTransport>(&row.get::<_, String>(2)?)?,
                    tool_timeout_secs: row
                        .get::<_, Option<i64>>(3)?
                        .and_then(|seconds| u64::try_from(seconds).ok()),
                })
            },
        )?;
        let presets = load_readable(
            conn,
            "SELECT data_json, name FROM presets ORDER BY sort_order, name, id",
            ("Preset", 1),
            &mut unreadable,
            |row| Ok(serde_json::from_str(&row.get::<_, String>(0)?)?),
        )?;
        let prompts = load_readable(
            conn,
            "SELECT id, slug, title, description, category, body, tags_json,
                    is_global, is_builtin, use_count, updated_at
             FROM prompt_templates ORDER BY slug",
            ("Prompt", 2),
            &mut unreadable,
            decode_prompt_template_row,
        )?;
        let providers = load_readable(
            conn,
            "SELECT id, kind, display_name, base_url FROM provider_configs
             ORDER BY sort_order, display_name, id",
            ("Provider", 2),
            &mut unreadable,
            |row| {
                Ok(LibraryProvider {
                    id: parse_text(&row.get::<_, String>(0)?)?,
                    kind: enum_from_string("provider kind", &row.get::<_, String>(1)?)?,
                    display_name: row.get(2)?,
                    base_url: row.get(3)?,
                })
            },
        )?;
        let knowledge_folders = load_readable(
            conn,
            "SELECT name, root_path FROM knowledge_folders ORDER BY name, id",
            ("Knowledge folder", 0),
            &mut unreadable,
            |row| {
                Ok(LibraryKnowledgeFolder {
                    name: row.get(0)?,
                    path: row.get(1)?,
                })
            },
        )?;
        let mut preferences: Option<AppPreferences> =
            match get_setting_tx(conn, PREFERENCES_SETTING_KEY) {
                Ok(None) => Some(AppPreferences::for_new_profile()),
                Ok(Some(json)) => readable_preferences(&json),
                Err(error) if is_damaged_row(&error) => None,
                Err(error) => return Err(error),
            };
        match &mut preferences {
            Some(preferences) => preferences.sanitize(),
            None => unreadable.push("Settings".to_owned()),
        }
        Ok(Self {
            folders,
            servers,
            presets,
            prompts,
            providers,
            knowledge_folders,
            preferences,
            unreadable,
        })
    }
}

/// Decodes the saved preferences, unless a part of them cannot be read.
pub(super) fn readable_preferences(json: &str) -> Option<AppPreferences> {
    let decoded = AppPreferences::decode_stored(json);
    decoded
        .unreadable_fields
        .is_empty()
        .then_some(decoded.preferences)
}

/// Parses an id that is stored as text.
fn parse_text<T: DeserializeOwned>(text: &str) -> StoreResult<T> {
    Ok(serde_json::from_value(serde_json::Value::from(text))?)
}

/// Decodes every row, and only notes the names of the rows that are damaged. `kind` comes
/// with the column that holds the name.
fn load_readable<T>(
    conn: &Connection,
    sql: &str,
    (kind, name_column): (&'static str, usize),
    unreadable: &mut Vec<String>,
    decode: impl Fn(&Row<'_>) -> StoreResult<T>,
) -> StoreResult<Vec<T>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut decoded = Vec::new();
    while let Some(row) = rows.next()? {
        match decode(row) {
            Ok(item) => decoded.push(item),
            Err(error) if is_damaged_row(&error) => {
                unreadable.push(named(kind, &readable_start(row, name_column)));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(decoded)
}

/// `chat "Plan"`, for a list of items that are left out.
pub(super) fn named(kind: &str, name: &str) -> String {
    let name = clean_name(name, MAX_NAME_LENGTH);
    if name.is_empty() {
        format!("{kind} without a readable name")
    } else {
        format!("{kind} {}", quoted_title(&name))
    }
}
