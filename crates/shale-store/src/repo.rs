//! Repository layer: CRUD for every persisted entity plus cost analytics.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS, REDACTED_PLACEHOLDER};
use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionId, AssistantPreset, Conversation, ConversationId,
    ConversationSummary, ConversationTree, CoreError, CostPeriod, CostSummary, Folder, FolderId,
    McpServerConfig, McpTransport, Message, MessageId, MessageStatus, ModelCostBreakdown, PresetId,
    PromptCategory, PromptTemplate, ProviderConfig, ProviderId, ProviderKind, ResponseLatency,
    Role, SecretKey, SecretStore, TokenUsage, ToolCallRecord, estimate_cost_for_model,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

// ---------------------------------------------------------------------------
// Encoding helpers
// ---------------------------------------------------------------------------

pub(crate) fn to_micros(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_micros()
}

pub(crate) fn from_micros(ctx: &'static str, micros: i64) -> StoreResult<DateTime<Utc>> {
    DateTime::from_timestamp_micros(micros)
        .ok_or_else(|| StoreError::corrupt(ctx, format!("timestamp out of range: {micros}")))
}

/// Serializes a unit-variant enum to its bare string form (e.g. `"assistant"`).
pub(crate) fn enum_to_string<T: Serialize>(value: &T) -> StoreResult<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(StoreError::corrupt(
            "enum encoding",
            format!("expected string variant, got {other}"),
        )),
    }
}

pub(crate) fn enum_from_string<T: DeserializeOwned>(
    ctx: &'static str,
    value: &str,
) -> StoreResult<T> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(|e| StoreError::corrupt(ctx, e))
}

fn parse_id<T: FromStr<Err = uuid::Error>>(ctx: &'static str, s: &str) -> StoreResult<T> {
    s.parse::<T>()
        .map_err(|e| StoreError::corrupt(ctx, format!("invalid id {s:?}: {e}")))
}

fn parse_opt_id<T: FromStr<Err = uuid::Error>>(
    ctx: &'static str,
    s: Option<String>,
) -> StoreResult<Option<T>> {
    s.map(|s| parse_id::<T>(ctx, &s)).transpose()
}

fn parse_json<T: DeserializeOwned>(ctx: &'static str, s: &str) -> StoreResult<T> {
    serde_json::from_str(s).map_err(|e| StoreError::corrupt(ctx, e))
}

fn parse_opt_json<T: DeserializeOwned>(
    ctx: &'static str,
    s: Option<String>,
) -> StoreResult<Option<T>> {
    s.map(|s| parse_json(ctx, &s)).transpose()
}

fn opt_to_json<T: Serialize>(v: &Option<T>) -> StoreResult<Option<String>> {
    v.as_ref()
        .map(|v| serde_json::to_string(v).map_err(StoreError::from))
        .transpose()
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

const CONVERSATION_COLUMNS: &str =
    "id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf";

struct ConversationRow {
    id: String,
    title: String,
    folder_id: Option<String>,
    pinned: bool,
    preset_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    active_leaf: Option<String>,
}

impl ConversationRow {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            title: r.get(1)?,
            folder_id: r.get(2)?,
            pinned: r.get(3)?,
            preset_id: r.get(4)?,
            created_at: r.get(5)?,
            updated_at: r.get(6)?,
            active_leaf: r.get(7)?,
        })
    }

    fn into_conversation(self) -> StoreResult<Conversation> {
        Ok(Conversation {
            id: parse_id("conversation id", &self.id)?,
            title: self.title,
            folder_id: parse_opt_id("conversation folder", self.folder_id)?,
            pinned: self.pinned,
            preset_id: parse_opt_id("conversation preset", self.preset_id)?,
            created_at: from_micros("conversation created_at", self.created_at)?,
            updated_at: from_micros("conversation updated_at", self.updated_at)?,
            active_leaf: parse_opt_id("conversation active_leaf", self.active_leaf)?,
        })
    }
}

const MESSAGE_COLUMNS: &str = "id, conversation_id, parent_id, role, content, reasoning, model_id, \
     provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json, created_at";

struct MessageRow {
    id: String,
    conversation_id: String,
    parent_id: Option<String>,
    role: String,
    content: String,
    reasoning: Option<String>,
    model_id: Option<String>,
    provider_id: Option<String>,
    attachments_json: String,
    tool_calls_json: String,
    usage_json: Option<String>,
    latency_json: Option<String>,
    status_json: String,
    created_at: i64,
}

impl MessageRow {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            conversation_id: r.get(1)?,
            parent_id: r.get(2)?,
            role: r.get(3)?,
            content: r.get(4)?,
            reasoning: r.get(5)?,
            model_id: r.get(6)?,
            provider_id: r.get(7)?,
            attachments_json: r.get(8)?,
            tool_calls_json: r.get(9)?,
            usage_json: r.get(10)?,
            latency_json: r.get(11)?,
            status_json: r.get(12)?,
            created_at: r.get(13)?,
        })
    }

    fn into_message(self) -> StoreResult<Message> {
        let role = match self.role.as_str() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "system" => Role::System,
            "tool" => Role::Tool,
            other => enum_from_string("message role", other)?,
        };
        let attachments = if self.attachments_json == "[]" {
            Vec::new()
        } else {
            parse_json("message attachments", &self.attachments_json)?
        };
        let tool_calls = if self.tool_calls_json == "[]" {
            Vec::new()
        } else {
            parse_json("message tool calls", &self.tool_calls_json)?
        };
        let status = match self.status_json.as_str() {
            r#"{"status":"complete"}"# => MessageStatus::Complete,
            r#"{"status":"pending"}"# => MessageStatus::Pending,
            r#"{"status":"streaming"}"# => MessageStatus::Streaming,
            r#"{"status":"cancelled"}"# => MessageStatus::Cancelled,
            other => parse_json("message status", other)?,
        };
        Ok(Message {
            id: parse_id("message id", &self.id)?,
            conversation_id: parse_id("message conversation", &self.conversation_id)?,
            parent_id: parse_opt_id("message parent", self.parent_id)?,
            role,
            content: self.content,
            reasoning: self.reasoning,
            model_id: self.model_id,
            provider_id: self
                .provider_id
                .map(|p| enum_from_string::<ProviderKind>("message provider", &p))
                .transpose()?,
            attachments,
            tool_calls,
            usage: parse_opt_json("message usage", self.usage_json)?,
            latency: parse_opt_json("message latency", self.latency_json)?,
            created_at: from_micros("message created_at", self.created_at)?,
            status,
        })
    }
}

// ---------------------------------------------------------------------------
// Transaction-level primitives (shared with the importer)
// ---------------------------------------------------------------------------

pub(crate) fn conversation_exists_tx(conn: &Connection, id: ConversationId) -> StoreResult<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM conversations WHERE id = ?1")?
        .query_row(params![id.to_string()], |_| Ok(()))
        .optional()?
        .is_some())
}

pub(crate) fn insert_conversation_tx(conn: &Connection, c: &Conversation) -> StoreResult<()> {
    conn.prepare_cached(
        "INSERT INTO conversations (id, title, folder_id, pinned, preset_id, created_at, updated_at, active_leaf)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        c.id.to_string(),
        c.title,
        c.folder_id.map(|f| f.to_string()),
        c.pinned,
        c.preset_id.map(|p| p.to_string()),
        to_micros(c.created_at),
        to_micros(c.updated_at),
        c.active_leaf.map(|m| m.to_string()),
    ])?;
    Ok(())
}

fn message_status_kind(status: &MessageStatus) -> &'static str {
    match status {
        MessageStatus::Pending => "pending",
        MessageStatus::Streaming => "streaming",
        MessageStatus::Complete => "complete",
        MessageStatus::Cancelled => "cancelled",
        MessageStatus::Error(_) => "error",
    }
}

type UsageColumns = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn usage_columns(usage: Option<&TokenUsage>) -> UsageColumns {
    match usage {
        Some(u) => (
            Some(i64::try_from(u.input_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.output_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.reasoning_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.cached_tokens).unwrap_or(i64::MAX)),
            Some(i64::try_from(u.cache_creation_tokens).unwrap_or(i64::MAX)),
        ),
        None => (None, None, None, None, None),
    }
}

pub(crate) fn insert_message_tx(conn: &Connection, m: &Message) -> StoreResult<()> {
    let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
        usage_columns(m.usage.as_ref());
    conn.prepare_cached(
        "INSERT INTO messages (id, conversation_id, parent_id, role, content, reasoning, model_id,
             provider_id, attachments_json, tool_calls_json, usage_json, latency_json, status_json,
             created_at, status, usage_input_tokens, usage_output_tokens, usage_reasoning_tokens,
             usage_cached_tokens, usage_cache_creation_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
    )?
    .execute(params![
        m.id.to_string(),
        m.conversation_id.to_string(),
        m.parent_id.map(|p| p.to_string()),
        enum_to_string(&m.role)?,
        m.content,
        m.reasoning,
        m.model_id,
        m.provider_id.as_ref().map(enum_to_string).transpose()?,
        serde_json::to_string(&m.attachments)?,
        serde_json::to_string(&m.tool_calls)?,
        opt_to_json(&m.usage)?,
        opt_to_json(&m.latency)?,
        serde_json::to_string(&m.status)?,
        to_micros(m.created_at),
        message_status_kind(&m.status),
        in_tok,
        out_tok,
        reason_tok,
        cache_tok,
        cache_create_tok,
    ])?;
    Ok(())
}

pub(crate) fn upsert_preset_tx(
    conn: &Connection,
    preset: &AssistantPreset,
    sort_order: i64,
) -> StoreResult<()> {
    conn.prepare_cached(
        "INSERT INTO presets (id, name, hotkey_slot, sort_order, data_json)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
             name = excluded.name, hotkey_slot = excluded.hotkey_slot, data_json = excluded.data_json",
    )?
    .execute(params![
        preset.id.to_string(),
        preset.name,
        preset.hotkey_slot,
        sort_order,
        serde_json::to_string(preset)?
    ])?;
    Ok(())
}

pub(crate) fn upsert_provider_config_tx(
    conn: &Connection,
    cfg: &ProviderConfig,
    sort_order: i64,
) -> StoreResult<()> {
    conn.prepare_cached(
        "INSERT INTO provider_configs (id, kind, display_name, base_url, enabled, keychain_account, sort_order)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             kind = excluded.kind, display_name = excluded.display_name, base_url = excluded.base_url,
             enabled = excluded.enabled, keychain_account = excluded.keychain_account",
    )?
    .execute(params![
        cfg.id.to_string(),
        enum_to_string(&cfg.kind)?,
        cfg.display_name,
        cfg.base_url,
        cfg.enabled,
        cfg.keychain_account,
        sort_order
    ])?;
    Ok(())
}

pub(crate) fn get_setting_tx(conn: &Connection, key: &str) -> StoreResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn set_setting_tx(conn: &Connection, key: &str, value: &str) -> StoreResult<()> {
    conn.execute(
        "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn next_sort(conn: &Connection, table: &'static str) -> StoreResult<i64> {
    let sql = format!("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM {table}");
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

fn bump_updated_at(conn: &Connection, id: ConversationId, at: DateTime<Utc>) -> StoreResult<()> {
    conn.prepare_cached("UPDATE conversations SET updated_at = MAX(updated_at, ?2) WHERE id = ?1")?
        .execute(params![id.to_string(), to_micros(at)])?;
    Ok(())
}

fn expect_one(changed: usize, entity: &'static str, id: impl ToString) -> StoreResult<()> {
    if changed == 0 {
        Err(StoreError::not_found(entity, id))
    } else {
        Ok(())
    }
}

/// Ensures `parent_id` is not `message_id` itself, exists in `messages`, and
/// belongs to `conversation_id`.
fn validate_parent_in_conversation(
    conn: &Connection,
    conversation_id: ConversationId,
    message_id: MessageId,
    parent_id: MessageId,
) -> StoreResult<()> {
    if parent_id == message_id {
        return Err(StoreError::Core(CoreError::CycleDetected(message_id)));
    }
    let parent_conv: Option<String> = conn
        .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
        .query_row(params![parent_id.to_string()], |r| r.get(0))
        .optional()?;
    match parent_conv {
        None => Err(StoreError::Core(CoreError::ParentNotFound(parent_id))),
        Some(actual_str) => {
            let actual: ConversationId = parse_id("message conversation", &actual_str)?;
            if actual != conversation_id {
                Err(StoreError::Core(CoreError::ConversationMismatch {
                    message_id: parent_id,
                    expected: conversation_id,
                    actual,
                }))
            } else {
                Ok(())
            }
        }
    }
}

/// Ensures `message_id` exists in `messages` and belongs to `conversation_id`.
fn validate_message_in_conversation(
    conn: &Connection,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> StoreResult<()> {
    let msg_conv: Option<String> = conn
        .prepare_cached("SELECT conversation_id FROM messages WHERE id = ?1")?
        .query_row(params![message_id.to_string()], |r| r.get(0))
        .optional()?;
    match msg_conv {
        None => Err(StoreError::Core(CoreError::MessageNotFound(message_id))),
        Some(actual_str) => {
            let actual: ConversationId = parse_id("message conversation", &actual_str)?;
            if actual != conversation_id {
                Err(StoreError::Core(CoreError::ConversationMismatch {
                    message_id,
                    expected: conversation_id,
                    actual,
                }))
            } else {
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// MCP secret handling
// ---------------------------------------------------------------------------

/// Keychain account holding the value of MCP server `server_id`'s env var `key`.
#[must_use]
pub fn mcp_env_account(server_id: &str, key: &str) -> String {
    format!("mcp:{server_id}:env:{key}")
}

/// Keychain account holding the value of MCP server `server_id`'s HTTP header `key`.
#[must_use]
pub fn mcp_header_account(server_id: &str, key: &str) -> String {
    format!("mcp:{server_id}:header:{key}")
}

/// Keychain account holding any stripped query string for an HTTP MCP server URL.
#[must_use]
pub fn mcp_url_query_account(server_id: &str) -> String {
    format!("mcp:{server_id}:url:query")
}

/// Validates an HTTP MCP server URL and separates any query string into a secret
/// value so SQLite never stores raw query tokens, fragments, or embedded userinfo.
fn validate_and_strip_mcp_http_url(raw: &str) -> StoreResult<(String, Option<String>)> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(
            "HTTP MCP URL must not contain control characters".into(),
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(
            "HTTP MCP URL must not be empty".into(),
        )));
    }

    // Fragments are never sent over HTTP; drop any `#...` portion so it is never stored.
    let before_fragment = trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before);
    let (before_query, query_opt) = match before_fragment.split_once('?') {
        Some((before, q)) => (before, Some(q)),
        None => (before_fragment, None),
    };

    // Inspect the authority segment (between `://` or `//` and the first `/`) for
    // embedded `userinfo@` credentials and reject them outright.
    let authority_rest = if let Some(pos) = before_query.find("://")
        && !before_query[..pos].contains('/')
    {
        &before_query[pos + 3..]
    } else if let Some(stripped) = before_query.strip_prefix("//") {
        stripped
    } else {
        before_query
    };
    let authority = authority_rest
        .split_once('/')
        .map_or(authority_rest, |(auth, _)| auth);
    if authority.contains('@') {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(
            "HTTP MCP URL must not embed userinfo credentials".into(),
        )));
    }

    match query_opt {
        Some(q) if !q.is_empty() => {
            let redacted_url = format!("{before_query}?{REDACTED_PLACEHOLDER}");
            if q == REDACTED_PLACEHOLDER {
                // Round-tripped redacted URL from UI: preserve existing query secret if present.
                Ok((redacted_url, Some(String::new())))
            } else {
                Ok((redacted_url, Some(q.to_owned())))
            }
        }
        _ => Ok((before_query.to_owned(), None)),
    }
}

/// Splits a transport into a secret-free copy (values blanked, HTTP query tokens
/// redacted) and the `(account, value)` pairs to place in the secret store.
fn strip_transport(
    server_id: &str,
    transport: &McpTransport,
) -> StoreResult<(McpTransport, Vec<(String, String)>)> {
    match transport {
        McpTransport::Stdio { command, args, env } => {
            let mut secrets = Vec::with_capacity(env.len());
            let mut blanked = BTreeMap::new();
            for (k, v) in env {
                secrets.push((mcp_env_account(server_id, k), v.clone()));
                blanked.insert(k.clone(), String::new());
            }
            Ok((
                McpTransport::Stdio {
                    command: command.clone(),
                    args: args.clone(),
                    env: blanked,
                },
                secrets,
            ))
        }
        McpTransport::Http { url, headers } => {
            let (safe_url, query_secret) = validate_and_strip_mcp_http_url(url)?;
            let mut secrets =
                Vec::with_capacity(headers.len() + usize::from(query_secret.is_some()));
            let mut blanked = BTreeMap::new();
            for (k, v) in headers {
                secrets.push((mcp_header_account(server_id, k), v.clone()));
                blanked.insert(k.clone(), String::new());
            }
            if let Some(query_val) = query_secret {
                secrets.push((mcp_url_query_account(server_id), query_val));
            }
            Ok((
                McpTransport::Http {
                    url: safe_url,
                    headers: blanked,
                },
                secrets,
            ))
        }
    }
}

fn transport_accounts(server_id: &str, transport: &McpTransport) -> Vec<String> {
    match transport {
        McpTransport::Stdio { env, .. } => {
            env.keys().map(|k| mcp_env_account(server_id, k)).collect()
        }
        McpTransport::Http { url, headers } => {
            let mut accounts: Vec<String> = headers
                .keys()
                .map(|k| mcp_header_account(server_id, k))
                .collect();
            if url.contains('?') {
                accounts.push(mcp_url_query_account(server_id));
            }
            accounts
        }
    }
}

enum SecretOp {
    Set(String, SecretKey),
    Delete(String),
}

/// Applies `ops` against `secrets`, recording each account's prior value so
/// callers can roll back on subsequent secret-store or SQLite commit failures.
fn apply_secret_ops(
    secrets: &dyn SecretStore,
    ops: Vec<SecretOp>,
) -> StoreResult<Vec<(String, Option<SecretKey>)>> {
    let mut rollback: Vec<(String, Option<SecretKey>)> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            SecretOp::Set(account, value) => {
                let prev = match secrets.get(&account) {
                    Ok(prev) => prev,
                    Err(err) => {
                        rollback_secret_ops(secrets, rollback);
                        return Err(err.into());
                    }
                };
                if let Err(err) = secrets.set(&account, &value) {
                    rollback_secret_ops(secrets, rollback);
                    return Err(err.into());
                }
                rollback.push((account, prev));
            }
            SecretOp::Delete(account) => {
                let prev = match secrets.get(&account) {
                    Ok(prev) => prev,
                    Err(err) => {
                        rollback_secret_ops(secrets, rollback);
                        return Err(err.into());
                    }
                };
                if let Err(err) = secrets.delete(&account) {
                    rollback_secret_ops(secrets, rollback);
                    return Err(err.into());
                }
                rollback.push((account, prev));
            }
        }
    }
    Ok(rollback)
}

/// Restores accounts modified by [`apply_secret_ops`] in reverse order.
/// Never logs secret values.
fn rollback_secret_ops(secrets: &dyn SecretStore, rollback: Vec<(String, Option<SecretKey>)>) {
    for (account, prev) in rollback.into_iter().rev() {
        let res = match prev {
            Some(old_value) => secrets.set(&account, &old_value),
            None => secrets.delete(&account),
        };
        if let Err(err) = res {
            tracing::warn!(
                account = %account,
                error = %err,
                "failed to roll back MCP secret mutation"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Store API
// ---------------------------------------------------------------------------

/// Conversations.
impl Store {
    /// Inserts a new conversation header.
    pub fn create_conversation(&self, conversation: &Conversation) -> StoreResult<()> {
        self.with_conn(|conn| insert_conversation_tx(conn, conversation))
    }

    /// Returns `true` if the conversation exists.
    pub fn conversation_exists(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_read_conn(|conn| conversation_exists_tx(conn, id))
    }

    /// Loads a conversation header without its messages.
    pub fn get_conversation(&self, id: ConversationId) -> StoreResult<Conversation> {
        self.with_read_conn(|conn| load_conversation(conn, id))
    }

    /// Loads the whole conversation (every branch) in one indexed query.
    pub fn load_tree(&self, id: ConversationId) -> StoreResult<ConversationTree> {
        self.record_load_tree_call();
        let (conversation, raw_rows) = self.with_read_snapshot(|conn| {
            let conversation = load_conversation(conn, id)?;
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id = ?1 ORDER BY created_at ASC"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(params![id.to_string()], MessageRow::read)?;
            let mut raw_rows = Vec::new();
            for row in rows {
                raw_rows.push(row?);
            }
            Ok((conversation, raw_rows))
        })?;
        let mut messages = Vec::with_capacity(raw_rows.len());
        for row in raw_rows {
            messages.push(row.into_message()?);
        }
        Ok(ConversationTree::from_messages(conversation, messages)?)
    }

    /// Persists a complete tree (header and every message) atomically.
    ///
    /// Useful for forks produced by [`ConversationTree::fork_from`].
    pub fn save_tree(&self, tree: &ConversationTree) -> StoreResult<()> {
        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        self.with_tx(|tx| {
            let conv = tree.conversation();
            insert_conversation_tx(tx, conv)?;
            for m in &messages {
                insert_message_tx(tx, m)?;
            }
            for m in &messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, m.conversation_id, m.id, parent_id)?;
                }
            }
            if let Some(leaf_id) = conv.active_leaf {
                validate_message_in_conversation(tx, conv.id, leaf_id)?;
            }
            Ok(())
        })
    }

    /// Lists conversations: pinned first, then most recently updated.
    pub fn list_conversations(&self) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(None)
    }

    /// Lists conversations in `folder` (`None` = unfiled), same ordering.
    pub fn list_conversations_in_folder(
        &self,
        folder: Option<FolderId>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.list_conversations_where(Some(folder))
    }

    /// Loads a single conversation's sidebar summary by primary key without
    /// scanning the full conversations table.
    pub fn get_conversation_summary(&self, id: ConversationId) -> StoreResult<ConversationSummary> {
        self.with_conn(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id,
                            c.created_at, c.updated_at, c.message_count, c.last_preview
                     FROM conversations c
                     WHERE c.id = ?1",
                )?
                .query_row(params![id.to_string()], read_conversation_summary_row)
                .optional()?
                .ok_or_else(|| StoreError::not_found("conversation", id))?;
            build_conversation_summary(row)
        })
    }

    fn list_conversations_where(
        &self,
        folder: Option<Option<FolderId>>,
    ) -> StoreResult<Vec<ConversationSummary>> {
        self.with_read_conn(|conn| {
            let filter = match folder {
                None => "",
                Some(None) => "WHERE c.folder_id IS NULL",
                Some(Some(_)) => "WHERE c.folder_id = ?1",
            };
            let sql = format!(
                "SELECT c.id, c.title, c.folder_id, c.pinned, c.preset_id,
                        c.created_at, c.updated_at, c.message_count, c.last_preview
                 FROM conversations c {filter}
                 ORDER BY c.pinned DESC, c.updated_at DESC, c.id"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows = match folder {
                Some(Some(f)) => stmt
                    .query_map(params![f.to_string()], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                _ => stmt
                    .query_map([], read_conversation_summary_row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            rows.into_iter().map(build_conversation_summary).collect()
        })
    }

    /// Renames a conversation.
    pub fn rename_conversation(&self, id: ConversationId, title: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET title = ?2 WHERE id = ?1",
                params![id.to_string(), title],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Pins or unpins a conversation.
    pub fn set_conversation_pinned(&self, id: ConversationId, pinned: bool) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET pinned = ?2 WHERE id = ?1",
                params![id.to_string(), pinned],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Moves a conversation into `folder` (`None` removes it from any folder).
    pub fn move_conversation_to_folder(
        &self,
        id: ConversationId,
        folder: Option<FolderId>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET folder_id = ?2 WHERE id = ?1",
                params![id.to_string(), folder.map(|f| f.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Sets the preset associated with a conversation.
    pub fn set_conversation_preset(
        &self,
        id: ConversationId,
        preset: Option<PresetId>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE conversations SET preset_id = ?2 WHERE id = ?1",
                params![id.to_string(), preset.map(|p| p.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Updates which leaf message is the active branch tip.
    pub fn set_active_leaf(&self, id: ConversationId, leaf: Option<MessageId>) -> StoreResult<()> {
        self.with_tx(|tx| {
            if let Some(leaf_id) = leaf {
                if !conversation_exists_tx(tx, id)? {
                    return Err(StoreError::not_found("conversation", id));
                }
                validate_message_in_conversation(tx, id, leaf_id)?;
            }
            let n = tx.execute(
                "UPDATE conversations SET active_leaf = ?2 WHERE id = ?1",
                params![id.to_string(), leaf.map(|m| m.to_string())],
            )?;
            expect_one(n, "conversation", id)
        })
    }

    /// Deletes a conversation; messages and their FTS rows cascade away.
    /// Returns `false` if it did not exist.
    pub fn delete_conversation(&self, id: ConversationId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }

    /// Deletes a conversation atomically and returns the token-usage entries
    /// that belonged to it so callers can update cached cost summaries
    /// incrementally without rescanning the full `messages` table.
    pub fn delete_conversation_returning_usage(
        &self,
        id: ConversationId,
    ) -> StoreResult<(bool, Vec<DeletedUsageEntry>)> {
        self.with_tx(|tx| {
            let mut stmt = tx.prepare_cached(
                "SELECT created_at, provider_id, model_id,
                        usage_input_tokens, usage_output_tokens,
                        usage_reasoning_tokens, usage_cached_tokens,
                        usage_cache_creation_tokens
                 FROM messages
                 WHERE conversation_id = ?1
                   AND usage_input_tokens IS NOT NULL
                   AND provider_id IS NOT NULL
                   AND model_id IS NOT NULL",
            )?;
            let mut rows = stmt.query(params![id.to_string()])?;
            let mut removed = Vec::new();
            while let Some(row) = rows.next()? {
                let created_micros: i64 = row.get(0)?;
                let provider: String = row.get(1)?;
                let model: String = row.get(2)?;
                let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider)
                else {
                    continue;
                };
                let created_at = from_micros("message created_at", created_micros)?;
                let usage = TokenUsage {
                    input_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                    output_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    reasoning_tokens: u64::try_from(row.get::<_, Option<i64>>(5)?.unwrap_or(0))
                        .unwrap_or(0),
                    cached_tokens: u64::try_from(row.get::<_, Option<i64>>(6)?.unwrap_or(0))
                        .unwrap_or(0),
                    cache_creation_tokens: u64::try_from(
                        row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    )
                    .unwrap_or(0),
                };
                removed.push((created_at, kind, model, usage));
            }
            drop(rows);
            drop(stmt);

            let deleted = tx.execute(
                "DELETE FROM conversations WHERE id = ?1",
                params![id.to_string()],
            )? > 0;
            Ok((deleted, removed))
        })
    }
}

/// Token usage record returned by [`Store::delete_conversation_returning_usage`].
pub type DeletedUsageEntry = (DateTime<Utc>, ProviderKind, String, TokenUsage);

type RawConversationSummaryRow = (
    String,
    String,
    Option<String>,
    bool,
    Option<String>,
    i64,
    i64,
    i64,
    Option<String>,
);

fn read_conversation_summary_row(r: &Row<'_>) -> rusqlite::Result<RawConversationSummaryRow> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, Option<String>>(2)?,
        r.get::<_, bool>(3)?,
        r.get::<_, Option<String>>(4)?,
        r.get::<_, i64>(5)?,
        r.get::<_, i64>(6)?,
        r.get::<_, i64>(7)?,
        r.get::<_, Option<String>>(8)?,
    ))
}

fn build_conversation_summary(row: RawConversationSummaryRow) -> StoreResult<ConversationSummary> {
    let (id, title, folder_id, pinned, preset_id, created, updated, count, preview) = row;
    Ok(ConversationSummary {
        id: parse_id("conversation id", &id)?,
        title,
        folder_id: parse_opt_id("conversation folder", folder_id)?,
        pinned,
        preset_id: parse_opt_id("conversation preset", preset_id)?,
        created_at: from_micros("conversation created_at", created)?,
        updated_at: from_micros("conversation updated_at", updated)?,
        message_count: usize::try_from(count).unwrap_or(0),
        preview,
    })
}

fn load_conversation(conn: &Connection, id: ConversationId) -> StoreResult<Conversation> {
    let sql = format!("SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE id = ?1");
    conn.prepare_cached(&sql)?
        .query_row(params![id.to_string()], ConversationRow::read)
        .optional()?
        .ok_or_else(|| StoreError::not_found("conversation", id))?
        .into_conversation()
}

/// Messages.
impl Store {
    /// Inserts one message and bumps the conversation's `updated_at`.
    pub fn insert_message(&self, message: &Message) -> StoreResult<()> {
        self.with_tx(|tx| {
            if let Some(parent_id) = message.parent_id {
                validate_parent_in_conversation(
                    tx,
                    message.conversation_id,
                    message.id,
                    parent_id,
                )?;
            }
            insert_message_tx(tx, message)?;
            bump_updated_at(tx, message.conversation_id, message.created_at)
        })
    }

    /// Inserts many messages atomically (parents may appear after children).
    pub fn insert_messages(&self, messages: &[Message]) -> StoreResult<()> {
        self.with_tx(|tx| {
            let mut latest: HashMap<ConversationId, DateTime<Utc>> = HashMap::new();
            for m in messages {
                insert_message_tx(tx, m)?;
                latest
                    .entry(m.conversation_id)
                    .and_modify(|t| *t = (*t).max(m.created_at))
                    .or_insert(m.created_at);
            }
            for m in messages {
                if let Some(parent_id) = m.parent_id {
                    validate_parent_in_conversation(tx, m.conversation_id, m.id, parent_id)?;
                }
            }
            for (id, at) in latest {
                bump_updated_at(tx, id, at)?;
            }
            Ok(())
        })
    }

    /// Loads a single message.
    pub fn get_message(&self, id: MessageId) -> StoreResult<Message> {
        self.with_read_conn(|conn| {
            let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id = ?1");
            conn.prepare_cached(&sql)?
                .query_row(params![id.to_string()], MessageRow::read)
                .optional()?
                .ok_or_else(|| StoreError::not_found("message", id))?
                .into_message()
        })
    }

    /// Overwrites every mutable field (content, reasoning, model, provider,
    /// attachments, tool calls, usage, latency, status) of an existing message.
    /// Identity, parent, role, conversation, and `created_at` never change.
    pub fn update_message(&self, m: &Message) -> StoreResult<()> {
        self.with_conn(|conn| {
            let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) =
                usage_columns(m.usage.as_ref());
            let n = conn
                .prepare_cached(
                    "UPDATE messages SET content = ?2, reasoning = ?3, model_id = ?4, provider_id = ?5,
                         attachments_json = ?6, tool_calls_json = ?7, usage_json = ?8,
                         latency_json = ?9, status_json = ?10, status = ?11,
                         usage_input_tokens = ?12, usage_output_tokens = ?13,
                         usage_reasoning_tokens = ?14, usage_cached_tokens = ?15,
                         usage_cache_creation_tokens = ?16
                     WHERE id = ?1",
                )?
                .execute(params![
                    m.id.to_string(),
                    m.content,
                    m.reasoning,
                    m.model_id,
                    m.provider_id.as_ref().map(enum_to_string).transpose()?,
                    serde_json::to_string(&m.attachments)?,
                    serde_json::to_string(&m.tool_calls)?,
                    opt_to_json(&m.usage)?,
                    opt_to_json(&m.latency)?,
                    serde_json::to_string(&m.status)?,
                    message_status_kind(&m.status),
                    in_tok,
                    out_tok,
                    reason_tok,
                    cache_tok,
                    cache_create_tok,
                ])?;
            expect_one(n, "message", m.id)
        })
    }

    /// Replaces a message's text (and reasoning), re-syncing the FTS index when
    /// the message is in a finalized status.
    pub fn update_message_content(
        &self,
        id: MessageId,
        content: &str,
        reasoning: Option<&str>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn
                .prepare_cached("UPDATE messages SET content = ?2, reasoning = ?3 WHERE id = ?1")?
                .execute(params![id.to_string(), content, reasoning])?;
            expect_one(n, "message", id)
        })
    }

    /// Appends streamed text and/or reasoning deltas to an existing message
    /// without transmitting the full accumulated content over the SQLite
    /// boundary.
    ///
    /// While the message's status is `pending` or `streaming`, the FTS5 update
    /// trigger is bypassed so periodic checkpoints do not churn the search
    /// index; the full text is indexed once when the message transitions to a
    /// finalized status (`complete`, `cancelled`, or `error`).
    pub fn append_message_content(
        &self,
        id: MessageId,
        content_delta: &str,
        reasoning_delta: Option<&str>,
    ) -> StoreResult<()> {
        let reasoning_delta = reasoning_delta.filter(|s| !s.is_empty());
        if content_delta.is_empty() && reasoning_delta.is_none() {
            return Ok(());
        }
        self.with_conn(|conn| {
            let n = match (content_delta.is_empty(), reasoning_delta) {
                (false, Some(r_delta)) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET content = content || ?2,
                             reasoning = COALESCE(reasoning, '') || ?3
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), content_delta, r_delta])?,
                (false, None) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET content = content || ?2
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), content_delta])?,
                (true, Some(r_delta)) => conn
                    .prepare_cached(
                        "UPDATE messages
                         SET reasoning = COALESCE(reasoning, '') || ?2
                         WHERE id = ?1",
                    )?
                    .execute(params![id.to_string(), r_delta])?,
                (true, None) => return Ok(()),
            };
            expect_one(n, "message", id)
        })
    }

    /// Updates a message's lifecycle status.
    pub fn update_message_status(&self, id: MessageId, status: &MessageStatus) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn
                .prepare_cached("UPDATE messages SET status_json = ?2, status = ?3 WHERE id = ?1")?
                .execute(params![
                    id.to_string(),
                    serde_json::to_string(status)?,
                    message_status_kind(status),
                ])?;
            expect_one(n, "message", id)
        })
    }

    /// Records (or clears) token usage for a message.
    pub fn update_message_usage(
        &self,
        id: MessageId,
        usage: Option<&TokenUsage>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let (in_tok, out_tok, reason_tok, cache_tok, cache_create_tok) = usage_columns(usage);
            let n = conn
                .prepare_cached(
                    "UPDATE messages
                     SET usage_json = ?2,
                         usage_input_tokens = ?3,
                         usage_output_tokens = ?4,
                         usage_reasoning_tokens = ?5,
                         usage_cached_tokens = ?6,
                         usage_cache_creation_tokens = ?7
                     WHERE id = ?1",
                )?
                .execute(params![
                    id.to_string(),
                    usage.map(serde_json::to_string).transpose()?,
                    in_tok,
                    out_tok,
                    reason_tok,
                    cache_tok,
                    cache_create_tok,
                ])?;
            expect_one(n, "message", id)
        })
    }

    /// Records (or clears) latency metrics for a message.
    pub fn update_message_latency(
        &self,
        id: MessageId,
        latency: Option<&ResponseLatency>,
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn
                .prepare_cached("UPDATE messages SET latency_json = ?2 WHERE id = ?1")?
                .execute(params![
                    id.to_string(),
                    latency.map(serde_json::to_string).transpose()?
                ])?;
            expect_one(n, "message", id)
        })
    }

    /// Replaces a message's tool call records.
    pub fn update_message_tool_calls(
        &self,
        id: MessageId,
        tool_calls: &[ToolCallRecord],
    ) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn
                .prepare_cached("UPDATE messages SET tool_calls_json = ?2 WHERE id = ?1")?
                .execute(params![id.to_string(), serde_json::to_string(tool_calls)?])?;
            expect_one(n, "message", id)
        })
    }

    /// Returns the highest message `seq` currently stored, or `0` if no messages exist.
    pub fn max_message_seq(&self) -> StoreResult<i64> {
        self.with_conn(|conn| {
            let max_seq: i64 =
                conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM messages", [], |r| {
                    r.get(0)
                })?;
            Ok(max_seq)
        })
    }

    /// Marks every `pending`/`streaming` message as `cancelled`.
    ///
    /// Call once at startup: such rows can only exist if the previous process
    /// died mid-stream. Uses the partial index `idx_messages_in_progress` on
    /// the real `status` column. Returns the number of repaired messages.
    pub fn recover_interrupted_messages(&self) -> StoreResult<usize> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE messages SET status_json = ?1, status = 'cancelled'
                 WHERE status IN ('pending', 'streaming')",
                params![serde_json::to_string(&MessageStatus::Cancelled)?],
            )?)
        })
    }

    /// Marks every `pending`/`streaming` message with `seq <= max_seq` as `cancelled`.
    ///
    /// Use with a `max_seq` captured via [`Self::max_message_seq`] before the engine begins
    /// processing commands so asynchronous startup recovery repairs orphaned rows from a prior
    /// crash without racing newly inserted live turns.
    pub fn recover_interrupted_messages_up_to(&self, max_seq: i64) -> StoreResult<usize> {
        if max_seq <= 0 {
            return Ok(0);
        }
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE messages SET status_json = ?1, status = 'cancelled'
                 WHERE seq <= ?2
                   AND status IN ('pending', 'streaming')",
                params![serde_json::to_string(&MessageStatus::Cancelled)?, max_seq],
            )?)
        })
    }

    /// Total number of stored messages across every conversation.
    pub fn count_messages(&self) -> StoreResult<u64> {
        self.with_read_conn(|conn| {
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            Ok(u64::try_from(n).unwrap_or(0))
        })
    }
}

/// Folders.
impl Store {
    /// Inserts a folder.
    pub fn create_folder(&self, folder: &Folder) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO folders (id, name, sort_order) VALUES (?1, ?2, ?3)",
                params![folder.id.to_string(), folder.name, folder.sort_order],
            )?;
            Ok(())
        })
    }

    /// Lists folders by `sort_order`, then name.
    pub fn list_folders(&self) -> StoreResult<Vec<Folder>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, sort_order FROM folders ORDER BY sort_order, name, id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i32>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(|(id, name, sort_order)| {
                    Ok(Folder {
                        id: parse_id("folder id", &id)?,
                        name,
                        sort_order,
                    })
                })
                .collect()
        })
    }

    /// Renames a folder.
    pub fn rename_folder(&self, id: FolderId, name: &str) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE folders SET name = ?2 WHERE id = ?1",
                params![id.to_string(), name],
            )?;
            expect_one(n, "folder", id)
        })
    }

    /// Changes a folder's sidebar position.
    pub fn set_folder_order(&self, id: FolderId, sort_order: i32) -> StoreResult<()> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE folders SET sort_order = ?2 WHERE id = ?1",
                params![id.to_string(), sort_order],
            )?;
            expect_one(n, "folder", id)
        })
    }

    /// Deletes a folder; its conversations become unfiled. Returns `false` if absent.
    pub fn delete_folder(&self, id: FolderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM folders WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}

/// Presets.
impl Store {
    /// Lists presets in display order.
    pub fn list_presets(&self) -> StoreResult<Vec<AssistantPreset>> {
        self.with_read_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT data_json FROM presets ORDER BY sort_order, name, id")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.iter().map(|j| parse_json("preset", j)).collect()
        })
    }

    /// Loads one preset.
    pub fn get_preset(&self, id: PresetId) -> StoreResult<AssistantPreset> {
        self.with_read_conn(|conn| {
            let json: String = conn
                .query_row(
                    "SELECT data_json FROM presets WHERE id = ?1",
                    params![id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::not_found("preset", id))?;
            parse_json("preset", &json)
        })
    }

    /// Inserts or updates a preset (new presets are appended to the end).
    pub fn upsert_preset(&self, preset: &AssistantPreset) -> StoreResult<()> {
        self.with_tx(|tx| {
            let order = next_sort(tx, "presets")?;
            upsert_preset_tx(tx, preset, order)
        })
    }

    /// Deletes a preset. Returns `false` if absent.
    pub fn delete_preset(&self, id: PresetId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM presets WHERE id = ?1", params![id.to_string()])? > 0)
        })
    }
}

pub(crate) fn upsert_prompt_template_tx(
    conn: &Connection,
    template: &PromptTemplate,
) -> StoreResult<()> {
    let slug = template.slug().trim().to_ascii_lowercase();
    let id = if template.id.trim().is_empty() {
        format!("custom:{slug}")
    } else {
        template.id.clone()
    };
    let tags_json = serde_json::to_string(&template.tags)?;
    let updated_at = if template.updated_at > 0 {
        template.updated_at
    } else {
        Utc::now().timestamp_millis()
    };
    let use_count = i64::try_from(template.use_count).unwrap_or(i64::MAX);
    conn.prepare_cached(
        "INSERT INTO prompt_templates
            (id, slug, title, description, category, body, tags_json, is_global, is_builtin, use_count, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
            slug = excluded.slug,
            title = excluded.title,
            description = excluded.description,
            category = excluded.category,
            body = excluded.body,
            tags_json = excluded.tags_json,
            is_global = excluded.is_global,
            is_builtin = excluded.is_builtin,
            use_count = excluded.use_count,
            updated_at = excluded.updated_at",
    )?
    .execute(params![
        id,
        slug,
        template.title,
        template.description,
        template.category.to_string(),
        template.body,
        tags_json,
        i64::from(template.is_global),
        i64::from(template.is_builtin),
        use_count,
        updated_at,
    ])?;
    Ok(())
}

fn decode_prompt_template_row(row: &Row<'_>) -> StoreResult<PromptTemplate> {
    let id: String = row.get(0)?;
    let slug: String = row.get(1)?;
    let title: String = row.get(2)?;
    let description: String = row.get(3)?;
    let category_raw: String = row.get(4)?;
    let body: String = row.get(5)?;
    let tags_json: String = row.get(6)?;
    let is_global: i64 = row.get(7)?;
    let is_builtin: i64 = row.get(8)?;
    let use_count_raw: i64 = row.get(9)?;
    let updated_at: i64 = row.get(10)?;

    let tags: Vec<String> = parse_json("prompt_template.tags", &tags_json)?;
    Ok(PromptTemplate {
        id,
        command: format!("/{slug}"),
        title,
        description,
        category: PromptCategory::from_str_lossy(&category_raw),
        body,
        tags,
        is_global: is_global != 0,
        is_builtin: is_builtin != 0,
        use_count: u64::try_from(use_count_raw).unwrap_or(0),
        updated_at,
    })
}

/// Reusable `/` slash-command prompt templates.
impl Store {
    /// Lists all persisted prompt templates ordered by `use_count DESC, slug ASC`.
    pub fn list_prompt_templates(&self) -> StoreResult<Vec<PromptTemplate>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, slug, title, description, category, body, tags_json,
                        is_global, is_builtin, use_count, updated_at
                 FROM prompt_templates
                 ORDER BY use_count DESC, slug ASC",
            )?;
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(decode_prompt_template_row(row)?);
            }
            Ok(out)
        })
    }

    /// Loads a single prompt template by command (e.g. `"/review"`) or slug (`"review"`).
    pub fn get_prompt_template(&self, command_or_slug: &str) -> StoreResult<PromptTemplate> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, slug, title, description, category, body, tags_json,
                        is_global, is_builtin, use_count, updated_at
                 FROM prompt_templates
                 WHERE slug = ?1",
            )?;
            let mut rows = stmt.query(params![slug])?;
            match rows.next()? {
                Some(row) => decode_prompt_template_row(row),
                None => Err(StoreError::not_found("prompt_template", command_or_slug)),
            }
        })
    }

    /// Inserts or updates a prompt template by `id`.
    ///
    /// Returns a SQLite constraint error if a different `id` attempts to claim an
    /// already-existing `slug`.
    pub fn upsert_prompt_template(&self, template: &PromptTemplate) -> StoreResult<()> {
        template
            .validate()
            .map_err(|err| StoreError::corrupt("prompt_template", err.to_string()))?;
        self.with_tx(|tx| upsert_prompt_template_tx(tx, template))
    }

    /// Deletes a prompt template by command (e.g. `"/review"`) or slug (`"review"`).
    /// Returns `false` if absent.
    pub fn delete_prompt_template(&self, command_or_slug: &str) -> StoreResult<bool> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM prompt_templates WHERE slug = ?1 OR id = ?2",
                params![slug, command_or_slug.trim()],
            )? > 0)
        })
    }

    /// Increments `use_count` for a prompt template by command or slug.
    pub fn record_prompt_template_use(&self, command_or_slug: &str) -> StoreResult<bool> {
        let slug = command_or_slug
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        let now = Utc::now().timestamp_millis();
        self.with_conn(|conn| {
            Ok(conn.execute(
                "UPDATE prompt_templates
                 SET use_count = use_count + 1, updated_at = ?2
                 WHERE slug = ?1",
                params![slug, now],
            )? > 0)
        })
    }

    /// Replaces the full persisted prompt template library atomically (used by JSON import).
    pub fn replace_all_prompt_templates(&self, templates: &[PromptTemplate]) -> StoreResult<()> {
        for tpl in templates {
            tpl.validate()
                .map_err(|err| StoreError::corrupt("prompt_template", err.to_string()))?;
        }
        self.with_tx(|tx| {
            tx.execute("DELETE FROM prompt_templates", [])?;
            for tpl in templates {
                upsert_prompt_template_tx(tx, tpl)?;
            }
            Ok(())
        })
    }
}

/// Provider configurations. These hold endpoints and the *name* of the
/// keychain account; API keys themselves live only in the secret store.
impl Store {
    /// Lists provider configurations in display order.
    pub fn list_provider_configs(&self) -> StoreResult<Vec<ProviderConfig>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, kind, display_name, base_url, enabled, keychain_account
                 FROM provider_configs ORDER BY sort_order, display_name, id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, bool>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter()
                .map(
                    |(id, kind, display_name, base_url, enabled, keychain_account)| {
                        Ok(ProviderConfig {
                            id: parse_id::<ProviderId>("provider id", &id)?,
                            kind: enum_from_string("provider kind", &kind)?,
                            display_name,
                            base_url,
                            enabled,
                            keychain_account,
                        })
                    },
                )
                .collect()
        })
    }

    /// Inserts or updates a provider configuration.
    pub fn upsert_provider_config(&self, cfg: &ProviderConfig) -> StoreResult<()> {
        self.with_tx(|tx| {
            let order = next_sort(tx, "provider_configs")?;
            upsert_provider_config_tx(tx, cfg, order)
        })
    }

    /// Deletes a provider configuration (the keychain entry is untouched).
    pub fn delete_provider_config(&self, id: ProviderId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM provider_configs WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }
}

/// MCP server configurations. Secret env/header values are stripped before
/// anything touches SQLite and are kept in the [`shale_core::SecretStore`]
/// under `mcp:<id>:env:<KEY>` / `mcp:<id>:header:<KEY>`.
///
/// Only env and header *values* are treated as secret. Do not put credentials
/// in `command`, `args`, or the URL.
impl Store {
    /// Lists MCP servers with secret values rehydrated from the secret store.
    pub fn list_mcp_servers(&self) -> StoreResult<Vec<McpServerConfig>> {
        let rows = self.with_read_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, transport_json, enabled, tool_timeout_secs FROM mcp_servers ORDER BY sort_order, name, id",
            )?;
            Ok(stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?)
        })?;
        rows.into_iter()
            .map(|(id, name, json, enabled, timeout)| {
                self.rehydrate_mcp(id, name, &json, enabled, timeout)
            })
            .collect()
    }

    /// Loads one MCP server with secrets rehydrated.
    pub fn get_mcp_server(&self, id: &str) -> StoreResult<McpServerConfig> {
        let row = self.with_read_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, name, transport_json, enabled, tool_timeout_secs FROM mcp_servers WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, bool>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                        ))
                    },
                )
                .optional()?)
        })?;
        let (id, name, json, enabled, timeout) =
            row.ok_or_else(|| StoreError::not_found("mcp server", id))?;
        self.rehydrate_mcp(id, name, &json, enabled, timeout)
    }

    fn rehydrate_mcp(
        &self,
        id: String,
        name: String,
        json: &str,
        enabled: bool,
        tool_timeout_secs: Option<i64>,
    ) -> StoreResult<McpServerConfig> {
        let mut transport: McpTransport = parse_json("mcp transport", json)?;
        let secrets = self.secrets();
        let fetch = |account: String| -> StoreResult<String> {
            Ok(secrets
                .get(&account)?
                .map(|s| s.expose().to_owned())
                .unwrap_or_default())
        };
        match &mut transport {
            McpTransport::Stdio { env, .. } => {
                for (k, v) in env.iter_mut() {
                    *v = fetch(mcp_env_account(&id, k))?;
                }
            }
            McpTransport::Http { url, headers } => {
                for (k, v) in headers.iter_mut() {
                    *v = fetch(mcp_header_account(&id, k))?;
                }
                let redacted_suffix = format!("?{REDACTED_PLACEHOLDER}");
                if let Some(base) = url.strip_suffix(&redacted_suffix) {
                    let query = fetch(mcp_url_query_account(&id))?;
                    if !query.is_empty() {
                        *url = format!("{base}?{query}");
                    } else {
                        *url = base.to_owned();
                    }
                }
            }
        }
        Ok(McpServerConfig {
            id,
            name,
            transport,
            enabled,
            tool_timeout_secs: tool_timeout_secs
                .and_then(|v| u64::try_from(v).ok())
                .map(|v| v.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)),
        })
    }

    /// Inserts or updates an MCP server. Secret values (env values, HTTP header
    /// values, and HTTP URL query strings) go exclusively to the secret store;
    /// SQLite receives only the secret-free, redacted transport.
    ///
    /// Existing keychain secrets for retained keys are preserved when an update
    /// carries empty redacted placeholder values (e.g. round-tripped from
    /// [`McpServerConfig::redacted_for_ui`]); removing a key or deleting the
    /// server deletes its corresponding secret-store entry.
    ///
    /// Executes the SQLite upsert inside a `BEGIN IMMEDIATE` transaction before
    /// mutating secrets, and rolls back both SQLite and secret-store mutations
    /// if either side fails so the two stores cannot diverge.
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> StoreResult<()> {
        let (stripped, secrets) = strip_transport(&server.id, &server.transport)?;
        let transport_json = serde_json::to_string(&stripped)?;
        let persisted_timeout = server.tool_timeout_secs.and_then(|secs| {
            i64::try_from(secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)).ok()
        });

        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let previous: Option<String> = tx
                .query_row(
                    "SELECT transport_json FROM mcp_servers WHERE id = ?1",
                    params![server.id],
                    |r| r.get(0),
                )
                .optional()?;
            let previous_accounts = match previous {
                Some(json) => {
                    let t: McpTransport = parse_json("mcp transport", &json)?;
                    transport_accounts(&server.id, &t)
                }
                None => Vec::new(),
            };

            let order = next_sort(&tx, "mcp_servers")?;
            tx.execute(
                "INSERT INTO mcp_servers (id, name, transport_json, enabled, sort_order, tool_timeout_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                     name = excluded.name, transport_json = excluded.transport_json,
                     enabled = excluded.enabled, tool_timeout_secs = excluded.tool_timeout_secs",
                params![
                    server.id,
                    server.name,
                    transport_json,
                    server.enabled,
                    order,
                    persisted_timeout
                ],
            )?;

            let mut kept = Vec::with_capacity(secrets.len());
            let mut ops = Vec::with_capacity(secrets.len() + previous_accounts.len());
            for (account, value) in secrets {
                kept.push(account.clone());
                if value.is_empty() {
                    if !previous_accounts.contains(&account) {
                        // Brand-new key with empty value: ensure no stale secret exists.
                        ops.push(SecretOp::Delete(account));
                    }
                } else {
                    ops.push(SecretOp::Set(account, SecretKey::new(value)));
                }
            }
            for account in previous_accounts.into_iter().filter(|a| !kept.contains(a)) {
                ops.push(SecretOp::Delete(account));
            }

            let rollback = apply_secret_ops(self.secrets().as_ref(), ops)?;
            if let Err(err) = tx.commit() {
                rollback_secret_ops(self.secrets().as_ref(), rollback);
                return Err(err.into());
            }
            Ok(())
        })
    }

    /// Toggles an MCP server's `enabled` flag without touching or round-tripping
    /// any stored credentials, returning the rehydrated server config.
    pub fn set_mcp_server_enabled(&self, id: &str, enabled: bool) -> StoreResult<McpServerConfig> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE mcp_servers SET enabled = ?2 WHERE id = ?1",
                params![id, enabled],
            )?;
            expect_one(n, "mcp server", id)
        })?;
        self.get_mcp_server(id)
    }

    /// Deletes an MCP server and its secrets. Returns `false` if absent.
    ///
    /// Executes the SQLite `DELETE` inside a `BEGIN IMMEDIATE` transaction
    /// before removing secret-store entries, and rolls back both stores if
    /// either secret removal or commit fails.
    pub fn delete_mcp_server(&self, id: &str) -> StoreResult<bool> {
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let previous: Option<String> = tx
                .query_row(
                    "SELECT transport_json FROM mcp_servers WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(json) = previous else {
                return Ok(false);
            };
            let transport: McpTransport = parse_json("mcp transport", &json)?;
            let changed = tx.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
            if changed == 0 {
                return Ok(false);
            }
            let ops = transport_accounts(id, &transport)
                .into_iter()
                .map(SecretOp::Delete)
                .collect();
            let rollback = apply_secret_ops(self.secrets().as_ref(), ops)?;
            if let Err(err) = tx.commit() {
                rollback_secret_ops(self.secrets().as_ref(), rollback);
                return Err(err.into());
            }
            Ok(true)
        })
    }
}

/// Arena sessions.
impl Store {
    /// Inserts or replaces an arena session.
    pub fn save_arena_session(&self, session: &ArenaSession) -> StoreResult<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO arena_sessions (id, prompt, columns_json, winner, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                     prompt = excluded.prompt, columns_json = excluded.columns_json,
                     winner = excluded.winner",
                params![
                    session.id.to_string(),
                    session.prompt,
                    serde_json::to_string(&session.columns)?,
                    session.winner.map(|w| w as i64),
                    to_micros(session.created_at),
                ],
            )?;
            Ok(())
        })
    }

    /// Loads one arena session.
    pub fn load_arena_session(&self, id: ArenaSessionId) -> StoreResult<ArenaSession> {
        self.with_read_conn(|conn| {
            let row = conn
                .prepare_cached(
                    "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions WHERE id = ?1",
                )?
                .query_row(params![id.to_string()], arena_row)
                .optional()?
                .ok_or_else(|| StoreError::not_found("arena session", id))?;
            arena_from_row(row)
        })
    }

    /// Lists arena sessions, newest first, up to `limit`.
    pub fn list_arena_sessions(&self, limit: usize) -> StoreResult<Vec<ArenaSession>> {
        self.with_read_conn(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT id, prompt, columns_json, winner, created_at FROM arena_sessions
                 ORDER BY created_at DESC, id LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![i64::try_from(limit).unwrap_or(i64::MAX)], arena_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(arena_from_row).collect()
        })
    }

    /// Deletes an arena session. Returns `false` if absent.
    pub fn delete_arena_session(&self, id: ArenaSessionId) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute(
                "DELETE FROM arena_sessions WHERE id = ?1",
                params![id.to_string()],
            )? > 0)
        })
    }
}

type ArenaRow = (String, String, String, Option<i64>, i64);

fn arena_row(r: &Row<'_>) -> rusqlite::Result<ArenaRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
}

fn arena_from_row((id, prompt, columns, winner, created): ArenaRow) -> StoreResult<ArenaSession> {
    Ok(ArenaSession {
        id: parse_id("arena id", &id)?,
        prompt,
        columns: parse_json("arena columns", &columns)?,
        winner: winner.and_then(|w| usize::try_from(w).ok()),
        created_at: from_micros("arena created_at", created)?,
    })
}

/// Application settings (small key/value pairs; never put secrets here).
impl Store {
    /// Reads a setting.
    pub fn get_setting(&self, key: &str) -> StoreResult<Option<String>> {
        self.with_read_conn(|conn| get_setting_tx(conn, key))
    }

    /// Writes a setting.
    pub fn set_setting(&self, key: &str, value: &str) -> StoreResult<()> {
        self.with_conn(|conn| set_setting_tx(conn, key, value))
    }

    /// Removes a setting. Returns `false` if absent.
    pub fn delete_setting(&self, key: &str) -> StoreResult<bool> {
        self.with_conn(|conn| {
            Ok(conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])? > 0)
        })
    }

    /// Reads and deserializes a JSON setting.
    pub fn get_setting_json<T: DeserializeOwned>(&self, key: &str) -> StoreResult<Option<T>> {
        self.get_setting(key)?
            .map(|s| parse_json("setting", &s))
            .transpose()
    }

    /// Serializes and writes a JSON setting.
    pub fn set_setting_json<T: Serialize>(&self, key: &str, value: &T) -> StoreResult<()> {
        self.set_setting(key, &serde_json::to_string(value)?)
    }
}

/// Analytics.
impl Store {
    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from the usage recorded on stored messages and arena session columns.
    ///
    /// Cost is priced per message with [`shale_core::estimate_cost_for_model`];
    /// arena columns use their recorded `cost_usd` when finite and non-negative,
    /// falling back to [`shale_core::estimate_cost_for_model`]. Models without
    /// known pricing contribute tokens and increment `unpriced_requests` instead
    /// of silently counting as `$0.00`.
    pub fn compute_cost_summary(&self) -> StoreResult<CostSummary> {
        self.compute_cost_summary_since(None)
    }

    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// for a [`CostPeriod`] evaluated relative to `now`.
    pub fn compute_cost_summary_for_period(
        &self,
        period: CostPeriod,
        now: DateTime<Utc>,
    ) -> StoreResult<CostSummary> {
        self.compute_cost_summary_since(period.since(now))
    }

    /// Aggregates request counts, token usage, and USD cost per provider/model
    /// from stored messages and arena sessions created at or after `since` (or
    /// all time when `since` is `None`).
    pub fn compute_cost_summary_since(
        &self,
        since: Option<DateTime<Utc>>,
    ) -> StoreResult<CostSummary> {
        self.with_read_snapshot(|conn| {
            let mut acc: HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)> =
                HashMap::new();
            let accumulate_message_group =
                |acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
                 row: &Row<'_>|
                 -> rusqlite::Result<()> {
                    let provider: String = row.get(0)?;
                    let model: String = row.get(1)?;
                    let count = u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0);
                    if count == 0 {
                        return Ok(());
                    }
                    let Ok(kind) = enum_from_string::<ProviderKind>("message provider", &provider)
                    else {
                        return Ok(());
                    };
                    let usage = TokenUsage {
                        input_tokens: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                        output_tokens: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                        reasoning_tokens: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                        cached_tokens: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                        cache_creation_tokens: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                    };
                    let cost = estimate_cost_for_model(kind, &model, &usage);
                    record_cost_group(acc, kind, model, count, usage, cost);
                    Ok(())
                };
            let accumulate_arena_row =
                |acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
                 row: &Row<'_>|
                 -> rusqlite::Result<()> {
                    let columns_json: String = row.get(0)?;
                    let Ok(columns) = serde_json::from_str::<Vec<ArenaColumn>>(&columns_json)
                    else {
                        return Ok(());
                    };
                    for col in columns {
                        let Some(usage) = col.usage else {
                            continue;
                        };
                        if col.model_id.is_empty() {
                            continue;
                        }
                        let cost = col
                            .cost_usd
                            .filter(|usd| usd.is_finite() && *usd >= 0.0)
                            .or_else(|| {
                                estimate_cost_for_model(col.provider_kind, &col.model_id, &usage)
                            });
                        record_cost_group(acc, col.provider_kind, col.model_id, 1, usage, cost);
                    }
                    Ok(())
                };

            if let Some(cutoff) = since {
                let cutoff_micros = to_micros(cutoff);
                let mut msg_stmt = conn.prepare_cached(
                    "SELECT provider_id, model_id, COUNT(*),
                            COALESCE(SUM(usage_input_tokens), 0),
                            COALESCE(SUM(usage_output_tokens), 0),
                            COALESCE(SUM(usage_reasoning_tokens), 0),
                            COALESCE(SUM(usage_cached_tokens), 0),
                            COALESCE(SUM(usage_cache_creation_tokens), 0)
                     FROM messages
                     WHERE usage_input_tokens IS NOT NULL
                       AND provider_id IS NOT NULL
                       AND model_id IS NOT NULL
                       AND created_at >= ?1
                     GROUP BY provider_id, model_id",
                )?;
                let mut msg_rows = msg_stmt.query(params![cutoff_micros])?;
                while let Some(row) = msg_rows.next()? {
                    accumulate_message_group(&mut acc, row)?;
                }

                let mut arena_stmt = conn.prepare_cached(
                    "SELECT columns_json FROM arena_sessions WHERE created_at >= ?1",
                )?;
                let mut arena_rows = arena_stmt.query(params![cutoff_micros])?;
                while let Some(row) = arena_rows.next()? {
                    accumulate_arena_row(&mut acc, row)?;
                }
            } else {
                let mut msg_stmt = conn.prepare_cached(
                    "SELECT provider_id, model_id, COUNT(*),
                            COALESCE(SUM(usage_input_tokens), 0),
                            COALESCE(SUM(usage_output_tokens), 0),
                            COALESCE(SUM(usage_reasoning_tokens), 0),
                            COALESCE(SUM(usage_cached_tokens), 0),
                            COALESCE(SUM(usage_cache_creation_tokens), 0)
                     FROM messages
                     WHERE usage_input_tokens IS NOT NULL
                       AND provider_id IS NOT NULL
                       AND model_id IS NOT NULL
                     GROUP BY provider_id, model_id",
                )?;
                let mut msg_rows = msg_stmt.query([])?;
                while let Some(row) = msg_rows.next()? {
                    accumulate_message_group(&mut acc, row)?;
                }

                let mut arena_stmt =
                    conn.prepare_cached("SELECT columns_json FROM arena_sessions")?;
                let mut arena_rows = arena_stmt.query([])?;
                while let Some(row) = arena_rows.next()? {
                    accumulate_arena_row(&mut acc, row)?;
                }
            }
            let breakdowns = acc
                .into_iter()
                .map(
                    |(
                        (provider_kind, model_id),
                        (request_count, unpriced_requests, usage, cost_usd),
                    )| {
                        ModelCostBreakdown {
                            provider_kind,
                            model_id,
                            request_count,
                            unpriced_requests,
                            usage,
                            cost_usd,
                        }
                    },
                )
                .collect();
            Ok(CostSummary::from_breakdowns(breakdowns))
        })
    }
}

fn record_cost_group(
    acc: &mut HashMap<(ProviderKind, String), (u64, u64, TokenUsage, f64)>,
    kind: ProviderKind,
    model: String,
    request_count: u64,
    usage: TokenUsage,
    cost: Option<f64>,
) {
    let entry = acc.entry((kind, model)).or_default();
    entry.0 = entry.0.saturating_add(request_count);
    match cost {
        Some(usd) => entry.3 += usd,
        None => entry.1 = entry.1.saturating_add(request_count),
    }
    entry.2 += usage;
}
