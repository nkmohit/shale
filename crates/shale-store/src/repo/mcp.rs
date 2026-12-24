//! MCP server configuration CRUD and secret-store isolation.

use std::collections::BTreeMap;
use std::sync::PoisonError;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use shale_core::mcp::{
    MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS, REDACTED_PLACEHOLDER,
    strip_redacted_query,
};
use shale_core::{
    CoreError, McpServerConfig, McpTransport, SecretKey, SecretStore, SecretTransaction,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};

use super::settings::{get_setting_tx, set_setting_tx};
use super::{expect_one, next_sort, parse_json};

/// Setting with the ids (JSON array) of the servers that
/// [`Store::pause_mcp_servers`] switched off.
///
/// Kept apart from the preferences document because windows save that document as a
/// whole and could write an outdated list back.
const PAUSED_MCP_SERVERS_SETTING_KEY: &str = "mcp.paused_servers.v1";

fn paused_server_ids(conn: &Connection) -> StoreResult<Vec<String>> {
    let Some(json) = get_setting_tx(conn, PAUSED_MCP_SERVERS_SETTING_KEY)? else {
        return Ok(Vec::new());
    };
    // An unreadable list must not block switching servers. Without it, no server is
    // brought back, which is the safe outcome.
    Ok(serde_json::from_str(&json).unwrap_or_else(|err| {
        tracing::warn!(error = %err, "ignoring an unreadable list of paused MCP servers");
        Vec::new()
    }))
}

fn set_paused_server_ids(conn: &Connection, ids: &[String]) -> StoreResult<()> {
    set_setting_tx(
        conn,
        PAUSED_MCP_SERVERS_SETTING_KEY,
        &serde_json::to_string(ids)?,
    )
}

/// Takes a server off the paused list because the user switched, saved or deleted it.
fn forget_paused_server(conn: &Connection, id: &str) -> StoreResult<()> {
    let mut ids = paused_server_ids(conn)?;
    if ids.iter().any(|paused| paused == id) {
        ids.retain(|paused| paused != id);
        set_paused_server_ids(conn, &ids)?;
    }
    Ok(())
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
    /// Keep the secret, but make sure it is not left in session memory only.
    Persist(String),
}

/// How to undo the changes made by [`apply_secret_ops`]. Dropping it keeps them.
enum SecretUndo<'a> {
    /// The store undoes its own changes because it cannot see prior values.
    Transaction(Box<dyn SecretTransaction + 'a>),
    /// Prior values to write back.
    PriorValues(&'a dyn SecretStore, Vec<(String, Option<SecretKey>)>),
}

impl SecretUndo<'_> {
    fn roll_back(self) {
        match self {
            Self::Transaction(transaction) => transaction.rollback(),
            Self::PriorValues(secrets, prior) => rollback_secret_ops(secrets, prior),
        }
    }
}

/// Applies `ops` against `secrets`, returning how to undo them if the SQLite
/// commit fails. Undoes them itself if one of them fails.
fn apply_secret_ops(secrets: &dyn SecretStore, ops: Vec<SecretOp>) -> StoreResult<SecretUndo<'_>> {
    if let Some(mut transaction) = secrets.begin_transaction() {
        for op in ops {
            let result = match op {
                SecretOp::Set(account, value) => transaction.set(&account, &value),
                SecretOp::Delete(account) => transaction.delete(&account),
                // Session-only storage is all there is while a transaction is open.
                SecretOp::Persist(_) => Ok(()),
            };
            if let Err(err) = result {
                transaction.rollback();
                return Err(err.into());
            }
        }
        return Ok(SecretUndo::Transaction(transaction));
    }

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
            SecretOp::Persist(account) => {
                // Nothing to undo: the change belongs to an earlier, committed save.
                if let Err(err) = secrets.persist_session_change(&account) {
                    rollback_secret_ops(secrets, rollback);
                    return Err(err.into());
                }
            }
        }
    }
    Ok(SecretUndo::PriorValues(secrets, rollback))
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

/// Result of [`Store::import_mcp_server`]. Carries the stored configuration
/// with its secrets rehydrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerImport {
    /// A new row was created. Its id differs from the requested one when that
    /// id already belonged to another server.
    Added(McpServerConfig),
    /// A server with the same name, transport and secrets already existed, so
    /// nothing was written.
    AlreadyPresent(McpServerConfig),
}

/// Copy of `transport` without the env vars or headers called one of `names`.
fn without_names(transport: &McpTransport, names: &[String]) -> McpTransport {
    let mut transport = transport.clone();
    match &mut transport {
        McpTransport::Stdio { env, .. } => env.retain(|key, _| !names.contains(key)),
        McpTransport::Http { headers, .. } => {
            headers.retain(|key, _| !names.iter().any(|name| name.eq_ignore_ascii_case(key)));
        }
    }
    transport
}

/// Whether two transports of server `server_id` would be persisted identically,
/// including their secret values.
fn same_stored_transport(
    server_id: &str,
    left: &McpTransport,
    right: &McpTransport,
) -> StoreResult<bool> {
    Ok(strip_transport(server_id, left)? == strip_transport(server_id, right)?)
}

/// Stored transport JSON of MCP server `id`, or `None` if there is no such server.
fn stored_transport_json(conn: &Connection, id: &str) -> StoreResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT transport_json FROM mcp_servers WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?)
}

/// MCP server configurations. Secret env/header values are stripped before
/// anything touches SQLite and are kept in the [`shale_core::SecretStore`]
/// under `mcp:<id>:env:<KEY>` / `mcp:<id>:header:<KEY>`.
///
/// Only env and header *values* are treated as secret. Do not put credentials
/// in `command`, `args`, or the URL.
impl Store {
    /// Lists MCP servers with secret values rehydrated from the secret store.
    ///
    /// A secret that the store does not hold (for example because the session
    /// runs without the OS keychain) stays recognizable: env and header keys keep
    /// an empty value, and a URL keeps its `?[REDACTED]` marker. Passing the
    /// config back to [`Self::upsert_mcp_server`] leaves that secret alone.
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
                if let Some(base) = strip_redacted_query(url) {
                    let query = fetch(mcp_url_query_account(&id))?;
                    // Otherwise keep the marker. Without it, saving the server
                    // again would look like the user removed the query.
                    if !query.is_empty() {
                        *url = format!("{base}?{query}");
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
    /// A preserved secret that the OS keychain rejected earlier in this session
    /// is written again, so success means that no secret is left behind in memory
    /// while the keychain is in use.
    ///
    /// If either SQLite or the secret store fails, the changes to both are rolled
    /// back so they cannot diverge.
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> StoreResult<()> {
        self.write_mcp_server(server, true).map(|_| ())
    }

    /// Adds an MCP server that came from an external file, never replacing an
    /// existing server.
    ///
    /// The requested id is only a suggestion: when another server owns it, the
    /// import gets the next free `<id>-2`, `<id>-3`, ... suffix. Imported files
    /// are untrusted (a cloned repository can ship one), and replacing a row
    /// would hand that server's stored credentials to a command or URL the file
    /// chose, because [`Self::upsert_mcp_server`] keeps secrets for empty values.
    /// For the same reason an empty imported value means "no secret" here, and
    /// any stale secret-store entry under the new id is deleted.
    ///
    /// Importing the same definition again returns
    /// [`McpServerImport::AlreadyPresent`] instead of accumulating copies.
    ///
    /// `unset_names` are env vars or headers that the file names without a usable
    /// value. They are ignored in that comparison, so a value the user has since
    /// entered for one does not make the next import add a second server.
    pub fn import_mcp_server(
        &self,
        server: &McpServerConfig,
        unset_names: &[String],
    ) -> StoreResult<McpServerImport> {
        let mut candidate = server.clone();
        let mut suffix = 2usize;
        loop {
            match self.get_mcp_server(&candidate.id) {
                Ok(existing) => {
                    if existing.name == candidate.name
                        && same_stored_transport(
                            &existing.id,
                            &without_names(&existing.transport, unset_names),
                            &candidate.transport,
                        )?
                    {
                        return Ok(McpServerImport::AlreadyPresent(existing));
                    }
                }
                Err(StoreError::NotFound { .. }) => {
                    // The insert re-checks the id inside its transaction, so a row
                    // created since the lookup is skipped rather than replaced.
                    if self.write_mcp_server(&candidate, false)? {
                        // The row is stored, so a failed read-back must not make the
                        // caller treat this server as not imported.
                        let added = self.get_mcp_server(&candidate.id).unwrap_or_else(|err| {
                            tracing::warn!(error = %err, "could not read back an imported MCP server");
                            candidate
                        });
                        return Ok(McpServerImport::Added(added));
                    }
                }
                Err(err) => return Err(err),
            }
            candidate.id = format!("{}-{suffix}", server.id);
            suffix += 1;
        }
    }

    /// Shared write path. Returns `false` without changing anything when the id
    /// is taken and `replace_existing` is not set.
    fn write_mcp_server(
        &self,
        server: &McpServerConfig,
        replace_existing: bool,
    ) -> StoreResult<bool> {
        let (stripped, secrets) = strip_transport(&server.id, &server.transport)?;
        let transport_json = serde_json::to_string(&stripped)?;
        let persisted_timeout = server.tool_timeout_secs.and_then(|secs| {
            i64::try_from(secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)).ok()
        });

        let secret_ops = |previous: Option<&McpTransport>| {
            if previous.is_some() && !replace_existing {
                return None;
            }
            let previous_accounts =
                previous.map_or_else(Vec::new, |t| transport_accounts(&server.id, t));
            let mut ops = Vec::with_capacity(secrets.len() + previous_accounts.len());
            for (account, value) in &secrets {
                ops.push(if !value.is_empty() {
                    SecretOp::Set(account.clone(), SecretKey::new(value.clone()))
                } else if previous_accounts.contains(account) {
                    SecretOp::Persist(account.clone())
                } else {
                    // Brand-new key with empty value: ensure no stale secret exists.
                    SecretOp::Delete(account.clone())
                });
            }
            for account in previous_accounts {
                if !secrets.iter().any(|(kept, _)| *kept == account) {
                    ops.push(SecretOp::Delete(account));
                }
            }
            Some(ops)
        };
        self.change_mcp_server(&server.id, secret_ops, |tx| {
            let order = next_sort(tx, "mcp_servers")?;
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
            // The saved definition may start something else than the paused one, and it
            // carries its own `enabled` flag.
            forget_paused_server(tx, &server.id)
        })
    }

    /// Whether a secret of `server` (environment variable, header or URL query)
    /// is held in memory only and will be lost on restart.
    #[must_use]
    pub fn mcp_server_has_session_only_secret(&self, server: &McpServerConfig) -> bool {
        transport_accounts(&server.id, &server.transport)
            .iter()
            .any(|account| self.secrets().is_session_only(account))
    }

    /// Changes the secrets and then the row of MCP server `id`, or neither.
    ///
    /// `secret_ops` derives the secret changes from the stored transport; `None`
    /// means there is nothing to do, and the result is then `false`.
    ///
    /// Keychain calls can wait on an OS prompt, so they (and undoing them) run
    /// without the database connection: chat messages can still be saved. The
    /// row is therefore checked again before it is written, and the change starts
    /// over if another process replaced it in the meantime.
    fn change_mcp_server(
        &self,
        id: &str,
        secret_ops: impl Fn(Option<&McpTransport>) -> Option<Vec<SecretOp>>,
        write_row: impl Fn(&Transaction<'_>) -> StoreResult<()>,
    ) -> StoreResult<bool> {
        let _changes = self
            .mcp_change_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            let previous = self.with_conn(|conn| stored_transport_json(conn, id))?;
            let transport: Option<McpTransport> = previous
                .as_deref()
                .map(|json| parse_json("mcp transport", json))
                .transpose()?;
            let Some(ops) = secret_ops(transport.as_ref()) else {
                return Ok(false);
            };

            let undo = apply_secret_ops(self.secrets().as_ref(), ops)?;
            let written = self.with_conn(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if stored_transport_json(&tx, id)? != previous {
                    return Ok(false);
                }
                write_row(&tx)?;
                tx.commit()?;
                Ok(true)
            });
            match written {
                Ok(true) => return Ok(true),
                Ok(false) => undo.roll_back(),
                Err(err) => {
                    undo.roll_back();
                    return Err(err);
                }
            }
        }
    }

    /// Toggles an MCP server's `enabled` flag without touching or round-tripping
    /// any stored credentials, returning the rehydrated server config.
    ///
    /// This is the user's own decision about one server, so
    /// [`Self::resume_mcp_servers`] no longer touches it.
    pub fn set_mcp_server_enabled(&self, id: &str, enabled: bool) -> StoreResult<McpServerConfig> {
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let n = tx.execute(
                "UPDATE mcp_servers SET enabled = ?2 WHERE id = ?1",
                params![id, enabled],
            )?;
            expect_one(n, "mcp server", id)?;
            forget_paused_server(&tx, id)?;
            tx.commit()?;
            Ok(())
        })?;
        self.get_mcp_server(id)
    }

    /// Ids of the servers that [`Self::resume_mcp_servers`] would switch on.
    pub fn paused_mcp_servers(&self) -> StoreResult<Vec<String>> {
        self.with_read_conn(paused_server_ids)
    }

    /// Switches every enabled MCP server off and remembers them, in one transaction.
    /// Returns their ids.
    ///
    /// Servers that are still paused from an earlier time stay on the list, so pausing
    /// again, for example after an import or from a second window, forgets none.
    pub fn pause_mcp_servers(&self) -> StoreResult<Vec<String>> {
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let enabled = tx
                .prepare("SELECT id FROM mcp_servers WHERE enabled = 1 ORDER BY sort_order")?
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()?;
            if enabled.is_empty() {
                return Ok(enabled);
            }
            tx.execute("UPDATE mcp_servers SET enabled = 0 WHERE enabled = 1", [])?;
            let mut paused = paused_server_ids(&tx)?;
            paused.retain(|id| !enabled.contains(id));
            paused.extend_from_slice(&enabled);
            set_paused_server_ids(&tx, &paused)?;
            tx.commit()?;
            Ok(enabled)
        })
    }

    /// Switches the servers of the last [`Self::pause_mcp_servers`] on again and
    /// forgets the list, in one transaction. Returns the ids that were switched on.
    ///
    /// Servers that the user switched, saved or deleted since are not on the list.
    pub fn resume_mcp_servers(&self) -> StoreResult<Vec<String>> {
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut resumed = Vec::new();
            for id in paused_server_ids(&tx)? {
                let changed = tx.execute(
                    "UPDATE mcp_servers SET enabled = 1 WHERE id = ?1 AND enabled = 0",
                    params![id],
                )?;
                if changed > 0 {
                    resumed.push(id);
                }
            }
            set_paused_server_ids(&tx, &[])?;
            tx.commit()?;
            Ok(resumed)
        })
    }

    /// Deletes an MCP server and its secrets. Returns `false` if absent.
    ///
    /// If either SQLite or the secret store fails, the changes to both are rolled
    /// back.
    pub fn delete_mcp_server(&self, id: &str) -> StoreResult<bool> {
        let secret_ops = |previous: Option<&McpTransport>| {
            let accounts = transport_accounts(id, previous?);
            Some(accounts.into_iter().map(SecretOp::Delete).collect())
        };
        self.change_mcp_server(id, secret_ops, |tx| {
            tx.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
            // A server added later under the same id must not inherit the entry.
            forget_paused_server(tx, id)
        })
    }
}
