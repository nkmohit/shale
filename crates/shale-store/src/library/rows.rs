//! Loads everything except chats and Arena runs through one connection, so that an export
//! sees one state of the database and an import sees its own transaction.

use rusqlite::{Connection, Row};
use serde::de::DeserializeOwned;
use shale_core::library::LibraryKnowledgeFolder;
use shale_core::{AppPreferences, AssistantPreset, Folder, McpTransport, PromptTemplate};

use crate::db::PREFERENCES_SETTING_KEY;
use crate::error::{StoreError, StoreResult};
use crate::repo::{decode_prompt_template_row, enum_from_string, get_setting_tx};

use super::format::{LibraryProvider, LibraryServer};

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
    /// Kinds of rows that could not be read, one entry for each row.
    pub(super) unreadable: Vec<&'static str>,
}

impl LibraryRows {
    pub(super) fn load(conn: &Connection) -> StoreResult<Self> {
        let mut unreadable = Vec::new();
        let folders = load_readable(
            conn,
            "SELECT id, name, sort_order FROM folders ORDER BY sort_order, name, id",
            "folder",
            &mut unreadable,
            |row| {
                Ok(Folder {
                    id: parse_text(&row.get::<_, String>(0)?)?,
                    name: row.get(1)?,
                    sort_order: row.get(2)?,
                })
            },
        )?;
        let servers = load_readable(
            conn,
            "SELECT id, name, transport_json, tool_timeout_secs FROM mcp_servers
             ORDER BY sort_order, name, id",
            "MCP server",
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
            "SELECT data_json FROM presets ORDER BY sort_order, name, id",
            "preset",
            &mut unreadable,
            |row| Ok(serde_json::from_str(&row.get::<_, String>(0)?)?),
        )?;
        let prompts = load_readable(
            conn,
            "SELECT id, slug, title, description, category, body, tags_json,
                    is_global, is_builtin, use_count, updated_at
             FROM prompt_templates ORDER BY slug",
            "prompt",
            &mut unreadable,
            decode_prompt_template_row,
        )?;
        let providers = load_readable(
            conn,
            "SELECT id, kind, display_name, base_url FROM provider_configs
             ORDER BY sort_order, display_name, id",
            "provider",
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
            "knowledge folder",
            &mut unreadable,
            |row| {
                Ok(LibraryKnowledgeFolder {
                    name: row.get(0)?,
                    path: row.get(1)?,
                })
            },
        )?;
        let mut preferences: Option<AppPreferences> =
            match get_setting_tx(conn, PREFERENCES_SETTING_KEY)? {
                None => Some(AppPreferences::default()),
                Some(json) => serde_json::from_str(&json).ok(),
            };
        match &mut preferences {
            Some(preferences) => preferences.sanitize(),
            None => unreadable.push("settings entry"),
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

/// Parses an id that is stored as text.
fn parse_text<T: DeserializeOwned>(text: &str) -> StoreResult<T> {
    Ok(serde_json::from_value(serde_json::Value::from(text))?)
}

/// Decodes every row, and only notes the rows that are damaged.
fn load_readable<T>(
    conn: &Connection,
    sql: &str,
    kind: &'static str,
    unreadable: &mut Vec<&'static str>,
    decode: impl Fn(&Row<'_>) -> StoreResult<T>,
) -> StoreResult<Vec<T>> {
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut decoded = Vec::new();
    while let Some(row) = rows.next()? {
        match decode(row) {
            Ok(item) => decoded.push(item),
            Err(
                StoreError::Json(_)
                | StoreError::Corrupt { .. }
                | StoreError::Sqlite(
                    rusqlite::Error::InvalidColumnType(..)
                    | rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::IntegralValueOutOfRange(..),
                ),
            ) => unreadable.push(kind),
            Err(err) => return Err(err),
        }
    }
    Ok(decoded)
}
