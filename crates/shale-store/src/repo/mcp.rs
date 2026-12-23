//! MCP server configuration CRUD and secret-store isolation.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS, REDACTED_PLACEHOLDER};
use shale_core::mcp_credentials::{
    arg_placeholder, first_unresolved_arg, mask_args, mask_url_path, placeholder_arg_index,
    url_path_is_masked,
};
use shale_core::{CoreError, McpServerConfig, McpTransport, SecretKey, SecretStore};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::integrity::checkpoint_store_wal;

use super::{expect_one, next_sort, parse_json};

// ---------------------------------------------------------------------------
// MCP secret handling
// ---------------------------------------------------------------------------

/// A secret-store account and the value to place in it.
type AccountSecret = (String, String);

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

/// Keychain account holding the full text of MCP server `server_id`'s stdio
/// argument at `index`, when that argument contains a credential.
#[must_use]
pub fn mcp_arg_account(server_id: &str, index: usize) -> String {
    format!("mcp:{server_id}:arg:{index}")
}

/// Keychain account holding the endpoint URL (without its query) of an HTTP MCP
/// server whose path contains a credential.
#[must_use]
pub fn mcp_url_path_account(server_id: &str) -> String {
    format!("mcp:{server_id}:url:path")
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

/// Endpoint URL without its query string.
fn url_base(url: &str) -> &str {
    url.split_once('?').map_or(url, |(base, _)| base)
}

/// Inline credentials that must stay in SQLite for now. See
/// [`resolve_masked_args`].
#[derive(Default)]
struct RetainedInline {
    args: Vec<usize>,
    url: bool,
}

/// Masks credentials found in the args or URL path of `transport` and returns
/// the `(account, value)` pairs to place in the secret store.
fn take_inline_credentials(
    server_id: &str,
    transport: &mut McpTransport,
    retained: &RetainedInline,
) -> Vec<AccountSecret> {
    let mut secrets = Vec::new();
    match transport {
        McpTransport::Stdio { args, .. } => {
            let masked = mask_args(args);
            for (index, (arg, masked)) in args.iter_mut().zip(masked).enumerate() {
                if *arg != masked && !retained.args.contains(&index) {
                    let value = std::mem::replace(arg, masked);
                    secrets.push((mcp_arg_account(server_id, index), value));
                }
            }
        }
        McpTransport::Http { url, .. } => {
            let base = url_base(url);
            let masked = mask_url_path(base);
            if masked != base && !retained.url {
                let value = base.to_owned();
                *url = format!("{masked}{}", &url[value.len()..]);
                secrets.push((mcp_url_path_account(server_id), value));
            }
        }
    }
    secrets
}

/// Resolves the placeholders of an edited argument list against the stored
/// arguments, returning the arguments and the keychain entries they keep.
///
/// A placeholder names the argument it came from, so its credential follows it
/// to a new position. If the stored argument is still plaintext (written before
/// arguments were protected), its text is carried over. It then stays in SQLite
/// when the secret store is volatile, because moving the only durable copy
/// there would lose the credential on exit.
fn resolve_masked_args(
    server_id: &str,
    args: &[String],
    previous: &[String],
    secrets: &dyn SecretStore,
    retained: &mut RetainedInline,
) -> StoreResult<(Vec<String>, Vec<AccountSecret>)> {
    if let Some(index) = first_unresolved_arg(previous, args) {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(format!(
            "argument {} was changed around a stored credential; enter its full value again",
            index + 1
        ))));
    }
    let mut resolved = Vec::with_capacity(args.len());
    let mut kept = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        let Some((source, stored)) =
            placeholder_arg_index(arg).and_then(|i| Some((i, previous.get(i)?)))
        else {
            resolved.push(arg.clone());
            continue;
        };
        if placeholder_arg_index(stored).is_none() {
            if !secrets.is_persistent() {
                retained.args.push(index);
            }
            resolved.push(stored.clone());
            continue;
        }
        resolved.push(arg.replace(&arg_placeholder(source), &arg_placeholder(index)));
        let account = mcp_arg_account(server_id, index);
        if source == index {
            // An empty value keeps the existing keychain entry.
            kept.push((account, String::new()));
        } else if let Some(value) = secrets.get(&mcp_arg_account(server_id, source))? {
            kept.push((account, value.expose().to_owned()));
        }
    }
    Ok((resolved, kept))
}

/// Resolves a masked URL path against the stored endpoint, like
/// [`resolve_masked_args`]. `url` has already had its query removed or redacted.
fn resolve_masked_url(
    server_id: &str,
    url: String,
    previous: Option<&str>,
    secrets: &dyn SecretStore,
    retained: &mut RetainedInline,
) -> StoreResult<(String, Option<AccountSecret>)> {
    let base = url_base(&url);
    if !url_path_is_masked(base) {
        return Ok((url, None));
    }
    let Some(stored) = previous
        .map(url_base)
        .filter(|stored| mask_url_path(stored) == base)
    else {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(
            "the URL was changed around a stored credential; enter the full URL again".into(),
        )));
    };
    if url_path_is_masked(stored) {
        return Ok((url, Some((mcp_url_path_account(server_id), String::new()))));
    }
    retained.url = !secrets.is_persistent();
    Ok((format!("{stored}{}", &url[base.len()..]), None))
}

/// Splits a transport into a secret-free copy (env and header values blanked,
/// argument, URL path, and query credentials masked) and the `(account, value)`
/// pairs to place in the secret store. An empty value keeps the existing entry.
///
/// `previous` is the transport stored in SQLite, used to resolve masked values
/// sent back by the UI.
fn strip_transport(
    server_id: &str,
    transport: &McpTransport,
    previous: Option<&McpTransport>,
    store: &dyn SecretStore,
) -> StoreResult<(McpTransport, Vec<AccountSecret>)> {
    let mut retained = RetainedInline::default();
    let (mut stripped, mut secrets) = match transport {
        McpTransport::Stdio { command, args, env } => {
            let previous_args = match previous {
                Some(McpTransport::Stdio { args, .. }) => args.as_slice(),
                _ => &[],
            };
            let (args, mut secrets) =
                resolve_masked_args(server_id, args, previous_args, store, &mut retained)?;
            let mut blanked = BTreeMap::new();
            for (k, v) in env {
                secrets.push((mcp_env_account(server_id, k), v.clone()));
                blanked.insert(k.clone(), String::new());
            }
            (
                McpTransport::Stdio {
                    command: command.clone(),
                    args,
                    env: blanked,
                },
                secrets,
            )
        }
        McpTransport::Http { url, headers } => {
            let (safe_url, query_secret) = validate_and_strip_mcp_http_url(url)?;
            let previous_url = match previous {
                Some(McpTransport::Http { url, .. }) => Some(url.as_str()),
                _ => None,
            };
            let (safe_url, kept_path) =
                resolve_masked_url(server_id, safe_url, previous_url, store, &mut retained)?;
            let mut secrets = Vec::with_capacity(headers.len() + 2);
            let mut blanked = BTreeMap::new();
            for (k, v) in headers {
                secrets.push((mcp_header_account(server_id, k), v.clone()));
                blanked.insert(k.clone(), String::new());
            }
            if let Some(query_val) = query_secret {
                secrets.push((mcp_url_query_account(server_id), query_val));
            }
            secrets.extend(kept_path);
            (
                McpTransport::Http {
                    url: safe_url,
                    headers: blanked,
                },
                secrets,
            )
        }
    };
    secrets.extend(take_inline_credentials(server_id, &mut stripped, &retained));
    Ok((stripped, secrets))
}

fn transport_accounts(server_id: &str, transport: &McpTransport) -> Vec<String> {
    match transport {
        McpTransport::Stdio { args, env, .. } => {
            let masked_args = args
                .iter()
                .enumerate()
                .filter(|(_, arg)| placeholder_arg_index(arg).is_some())
                .map(|(index, _)| mcp_arg_account(server_id, index));
            env.keys()
                .map(|k| mcp_env_account(server_id, k))
                .chain(masked_args)
                .collect()
        }
        McpTransport::Http { url, headers } => {
            let mut accounts: Vec<String> = headers
                .keys()
                .map(|k| mcp_header_account(server_id, k))
                .collect();
            if url.contains('?') {
                accounts.push(mcp_url_query_account(server_id));
            }
            if url_path_is_masked(url) {
                accounts.push(mcp_url_path_account(server_id));
            }
            accounts
        }
    }
}

/// Makes SQLite overwrite replaced row content with zeros instead of leaving it
/// in free space, for updates that remove a plaintext credential.
fn set_secure_delete(conn: &Connection, enabled: bool) -> StoreResult<()> {
    let sql = if enabled {
        "PRAGMA secure_delete = ON"
    } else {
        "PRAGMA secure_delete = OFF"
    };
    Ok(conn.query_row(sql, [], |_| Ok(()))?)
}

/// Outcome of [`Store::migrate_inline_mcp_credentials`], as server ids.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct McpCredentialMigration {
    /// Servers whose credentials now live only in the secret store.
    pub migrated: Vec<String>,
    /// Servers left unchanged, with credentials still in SQLite, because the
    /// secret store is volatile or rejected the write.
    pub deferred: Vec<String>,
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

/// MCP server configurations. Secret values are stripped before anything
/// touches SQLite and are kept in the [`shale_core::SecretStore`] under
/// `mcp:<id>:env:<KEY>`, `mcp:<id>:header:<KEY>`, `mcp:<id>:arg:<N>`,
/// `mcp:<id>:url:query`, and `mcp:<id>:url:path`.
///
/// Every env and header value is treated as secret. Credentials in `args` and
/// URL paths are recognised heuristically (see [`shale_core::mcp_credentials`]).
/// `command` is stored as is and must not contain credentials.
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
            McpTransport::Stdio { args, env, .. } => {
                for (k, v) in env.iter_mut() {
                    *v = fetch(mcp_env_account(&id, k))?;
                }
                for (index, arg) in args.iter_mut().enumerate() {
                    if placeholder_arg_index(arg).is_some() {
                        // A missing entry leaves the placeholder in place, which
                        // `shale-mcp` refuses to launch with.
                        let value = fetch(mcp_arg_account(&id, index))?;
                        if !value.is_empty() {
                            *arg = value;
                        }
                    }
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
                if url_path_is_masked(url) {
                    let base = fetch(mcp_url_path_account(&id))?;
                    if !base.is_empty() {
                        *url = format!("{base}{}", &url[url_base(url).len()..]);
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

    /// Moves credentials that earlier versions stored in plaintext args or URL
    /// paths into the secret store.
    ///
    /// A row is rewritten only after the secret store has returned the exact
    /// value it was given. With a volatile store, or when a write fails, the row
    /// stays as it is so the credential is not lost; a later call retries it.
    pub fn migrate_inline_mcp_credentials(&self) -> StoreResult<McpCredentialMigration> {
        let rows: Vec<(String, String)> = self.with_read_conn(|conn| {
            let mut stmt =
                conn.prepare("SELECT id, transport_json FROM mcp_servers ORDER BY sort_order, id")?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?)
        })?;
        let mut outcome = McpCredentialMigration::default();
        for (id, json) in rows {
            let mut transport: McpTransport = parse_json("mcp transport", &json)?;
            if take_inline_credentials(&id, &mut transport, &RetainedInline::default()).is_empty() {
                continue;
            }
            if !self.secrets().is_persistent() {
                outcome.deferred.push(id);
                continue;
            }
            match self.migrate_inline_credentials_of(&id) {
                Ok(()) => outcome.migrated.push(id),
                Err(err) => {
                    tracing::warn!(
                        server_id = %id,
                        error = %err,
                        "could not move MCP credentials to the secret store"
                    );
                    outcome.deferred.push(id);
                }
            }
        }
        if !outcome.migrated.is_empty()
            && let Err(err) = checkpoint_store_wal(self)
        {
            // The old rows remain in the WAL until the next checkpoint.
            tracing::warn!(error = %err, "WAL checkpoint after MCP credential migration failed");
        }
        Ok(outcome)
    }

    fn migrate_inline_credentials_of(&self, id: &str) -> StoreResult<()> {
        let secrets = self.secrets().as_ref();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Read again under the write lock: the server may have been edited.
            let json: Option<String> = tx
                .query_row(
                    "SELECT transport_json FROM mcp_servers WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(json) = json else {
                return Ok(());
            };
            let mut transport: McpTransport = parse_json("mcp transport", &json)?;
            let moved = take_inline_credentials(id, &mut transport, &RetainedInline::default());
            let transport_json = serde_json::to_string(&transport)?;
            let ops = moved
                .iter()
                .map(|(account, value)| {
                    SecretOp::Set(account.clone(), SecretKey::new(value.clone()))
                })
                .collect();
            let rollback = apply_secret_ops(secrets, ops)?;
            let commit = || -> StoreResult<()> {
                for (account, value) in &moved {
                    if secrets.get(account)?.is_none_or(|s| s.expose() != value) {
                        return Err(StoreError::SecretStore(format!(
                            "`{account}` could not be read back after it was stored"
                        )));
                    }
                }
                set_secure_delete(&tx, true)?;
                tx.execute(
                    "UPDATE mcp_servers SET transport_json = ?2 WHERE id = ?1",
                    params![id, transport_json],
                )?;
                Ok(tx.commit()?)
            };
            let result = commit();
            if result.is_err() {
                rollback_secret_ops(secrets, rollback);
            }
            set_secure_delete(conn, false)?;
            result
        })
    }

    /// Inserts or updates an MCP server. Secret values (env values, HTTP header
    /// values, HTTP URL query strings, and credentials recognised in args or the
    /// URL path) go to the secret store; SQLite receives the redacted transport.
    ///
    /// Existing keychain secrets are preserved when an update carries the empty
    /// values and placeholders of [`McpServerConfig::redacted_for_ui`]. A masked
    /// argument may move, but editing the text around its placeholder is an
    /// error because the stored value no longer applies. Removing a key or
    /// deleting the server deletes its corresponding secret-store entry.
    ///
    /// Executes the SQLite upsert inside a `BEGIN IMMEDIATE` transaction before
    /// mutating secrets, and rolls back both SQLite and secret-store mutations
    /// if either side fails so the two stores cannot diverge.
    pub fn upsert_mcp_server(&self, server: &McpServerConfig) -> StoreResult<()> {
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
            let previous: Option<McpTransport> = previous
                .map(|json| parse_json("mcp transport", &json))
                .transpose()?;
            let previous_accounts = previous
                .as_ref()
                .map(|t| transport_accounts(&server.id, t))
                .unwrap_or_default();
            let (stripped, secrets) = strip_transport(
                &server.id,
                &server.transport,
                previous.as_ref(),
                self.secrets().as_ref(),
            )?;
            let transport_json = serde_json::to_string(&stripped)?;
            // Rows from earlier versions may hold plaintext that this replaces.
            let replaces_plaintext = previous.is_some_and(|mut t| {
                !take_inline_credentials(&server.id, &mut t, &RetainedInline::default()).is_empty()
            });
            if replaces_plaintext {
                set_secure_delete(&tx, true)?;
            }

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
            if replaces_plaintext {
                set_secure_delete(conn, false)?;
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
