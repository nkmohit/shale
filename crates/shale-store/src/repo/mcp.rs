//! MCP server configuration CRUD and secret-store isolation.

use std::collections::BTreeMap;
use std::sync::PoisonError;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS, REDACTED_PLACEHOLDER};
use shale_core::mcp_credentials::{
    arg_placeholder, credentials_kept_for_other_server, first_unresolved_arg, is_same_origin,
    mask_args, mask_url_path, placeholder_arg_index, url_path_is_masked,
};
use shale_core::{
    CoreError, CoreResult, McpOAuthIndex, McpOAuthIndexStore, McpServerConfig, McpTransport,
    SecretKey, SecretStore, SecretTransaction,
};

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::integrity::checkpoint_store_wal;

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

/// Keychain account holding the full text of a stdio argument of MCP server
/// `server_id` that contains a credential. `credential_id` is the id in the
/// marker that replaces the credential in SQLite.
#[must_use]
pub fn mcp_arg_account(server_id: &str, credential_id: &str) -> String {
    format!("mcp:{server_id}:arg:{credential_id}")
}

/// Keychain account holding the endpoint URL (without its query) of an HTTP MCP
/// server whose path contains a credential, like [`mcp_arg_account`].
#[must_use]
pub fn mcp_url_path_account(server_id: &str, credential_id: &str) -> String {
    format!("mcp:{server_id}:url:path:{credential_id}")
}

const MARKER_PREFIX: &str = "[REDACTED-";

/// Text that stands for a credential in SQLite, and the id it names.
///
/// The id is random and never used again, so a row cannot load a credential that
/// was saved for something else. A position or name is not enough: the row and
/// the keychain drift apart when a server is edited while the keychain is out of
/// reach. Outside this module a credential is shown as [`arg_placeholder`] or
/// [`REDACTED_PLACEHOLDER`] instead.
fn new_marker() -> (String, String) {
    let id = uuid::Uuid::new_v4().simple().to_string();
    (format!("{MARKER_PREFIX}{id}]"), id)
}

/// Id named by the first marker in `text`.
fn marker_id(text: &str) -> Option<&str> {
    text.match_indices(MARKER_PREFIX).find_map(|(start, _)| {
        let rest = &text[start + MARKER_PREFIX.len()..];
        let id = rest.get(..32)?;
        (rest[32..].starts_with(']') && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
    })
}

/// Replaces the markers in `text` with `placeholder`. All of them name one id.
fn show_marker(text: &str, placeholder: &str) -> String {
    match marker_id(text) {
        Some(id) => text.replace(&format!("{MARKER_PREFIX}{id}]"), placeholder),
        None => text.to_owned(),
    }
}

/// Whether `value` could be what the stored `text` was before its credential was
/// replaced, so that the readable part of a row always holds.
fn fits_marker(text: &str, value: &str) -> bool {
    let shown = show_marker(text, "\0");
    let mut parts = shown.split('\0');
    let Some(mut rest) = parts.next().and_then(|first| value.strip_prefix(first)) else {
        return false;
    };
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        let Some(found) = rest.find(part) else {
            return false;
        };
        rest = &rest[found + part.len()..];
    }
    rest.is_empty()
}

/// Account of a header or query with the row text `stored`. It has an id only if
/// it was entered when the server got a new host, or was added while the keychain
/// was out of reach.
fn scoped_account(plain: String, stored: &str) -> String {
    match marker_id(stored) {
        Some(id) => format!("{plain}:{id}"),
        None => plain,
    }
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

/// Splits the value of a variable or header into what is stored in its place and what
/// goes to the secret store. The marker of a missing value is no secret and stays.
fn split_secret_value(value: &str) -> (String, String) {
    if value == REDACTED_PLACEHOLDER {
        (REDACTED_PLACEHOLDER.to_owned(), String::new())
    } else {
        (String::new(), value.to_owned())
    }
}

/// Marks the values that are still missing in `previous` and that `next` does not enter,
/// so that saving a server for another reason does not make it look complete.
///
/// `entered` tells whether the secret store gets a value for an account.
fn keep_missing_markers(
    server_id: &str,
    previous: &McpTransport,
    next: &mut McpTransport,
    entered: impl Fn(&str) -> bool,
) {
    let (previous, next, account): (_, _, fn(&str, &str) -> String) = match (previous, next) {
        (McpTransport::Stdio { env: previous, .. }, McpTransport::Stdio { env: next, .. }) => {
            (previous, next, mcp_env_account)
        }
        (
            McpTransport::Http {
                headers: previous, ..
            },
            McpTransport::Http { headers: next, .. },
        ) => (previous, next, mcp_header_account),
        _ => return,
    };
    for (name, value) in next {
        if previous.get(name).map(String::as_str) == Some(REDACTED_PLACEHOLDER)
            && !entered(&scoped_account(account(server_id, name), value))
        {
            *value = REDACTED_PLACEHOLDER.to_owned();
        }
    }
}

/// Splits a URL into the part before its query and the query, if it has one.
fn split_query(url: &str) -> (&str, Option<&str>) {
    match url.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (url, None),
    }
}

/// A transport as it is written to SQLite, and what the secret store gets.
#[derive(Default)]
struct StrippedCredentials {
    /// An empty value keeps the existing entry.
    secrets: Vec<AccountSecret>,
    /// Those of `secrets` that so far are plaintext in the stored row.
    moved: Vec<AccountSecret>,
}

struct StrippedTransport {
    transport: McpTransport,
    secrets: Vec<AccountSecret>,
    moved: Vec<AccountSecret>,
}

/// Rejects text that looks like a marker, which only this module may write.
fn reject_marker(text: &str) -> StoreResult<()> {
    if marker_id(text).is_none() {
        return Ok(());
    }
    Err(StoreError::Core(CoreError::InvalidMcpConfig(
        "an argument or the URL contains a marker that Shale reserves for stored credentials"
            .into(),
    )))
}

/// Replaces credentials in `args` with markers.
///
/// A placeholder names a position in `previous`, the stored arguments, and its
/// credential follows it to a new position without being read. If the stored
/// argument is still plaintext (written before arguments were protected), it
/// moves to the secret store only if that is `persistent`. Otherwise it stays in
/// SQLite, because the only durable copy would be lost on exit.
fn strip_args(
    server_id: &str,
    args: &[String],
    previous: &[String],
    persistent: bool,
    out: &mut StrippedCredentials,
) -> StoreResult<Vec<String>> {
    let shown = shown_args(previous);
    if let Some(index) = first_unresolved_arg(&shown, args) {
        return Err(StoreError::Core(CoreError::InvalidMcpConfig(format!(
            "argument {} was changed around a stored credential; enter its full value again",
            index + 1
        ))));
    }
    let masked = mask_args(args);
    let previous_masked = mask_args(&shown);
    let mut stripped = Vec::with_capacity(args.len());
    for (index, arg) in args.iter().enumerate() {
        reject_marker(arg)?;
        let kept = placeholder_arg_index(arg).and_then(|i| Some((i, previous.get(i)?)));
        let (source, value, masked) = match kept {
            Some((_, stored)) if let Some(id) = marker_id(stored) => {
                out.secrets
                    .push((mcp_arg_account(server_id, id), String::new()));
                stripped.push(stored.clone());
                continue;
            }
            Some((_, stored)) if !persistent => {
                stripped.push(stored.clone());
                continue;
            }
            Some((source, stored)) => (source, stored, &previous_masked[source]),
            None if masked[index] == *arg => {
                stripped.push(arg.clone());
                continue;
            }
            None => (index, arg, &masked[index]),
        };
        let (marker, id) = new_marker();
        let secret = (mcp_arg_account(server_id, &id), value.clone());
        if kept.is_some() {
            out.moved.push(secret.clone());
        }
        out.secrets.push(secret);
        stripped.push(masked.replace(&arg_placeholder(source), &marker));
    }
    Ok(stripped)
}

/// Replaces a credential in the path of `base`, an endpoint URL without its
/// query, like [`strip_args`].
fn strip_url_path(
    server_id: &str,
    base: &str,
    previous: Option<&str>,
    persistent: bool,
    out: &mut StrippedCredentials,
) -> StoreResult<String> {
    reject_marker(base)?;
    let is_kept = url_path_is_masked(base);
    let value = if is_kept {
        let Some(stored) = previous
            .filter(|stored| mask_url_path(&show_marker(stored, REDACTED_PLACEHOLDER)) == base)
        else {
            return Err(StoreError::Core(CoreError::InvalidMcpConfig(
                "the URL was changed around a stored credential; enter the full URL again".into(),
            )));
        };
        if let Some(id) = marker_id(stored) {
            out.secrets
                .push((mcp_url_path_account(server_id, id), String::new()));
            return Ok(stored.to_owned());
        }
        if !persistent {
            return Ok(stored.to_owned());
        }
        stored
    } else {
        base
    };
    let masked = mask_url_path(value);
    if masked == value {
        return Ok(value.to_owned());
    }
    let (marker, id) = new_marker();
    let secret = (mcp_url_path_account(server_id, &id), value.to_owned());
    if is_kept {
        out.moved.push(secret.clone());
    }
    out.secrets.push(secret);
    Ok(masked.replace(REDACTED_PLACEHOLDER, &marker))
}

/// Splits a transport into the secret-free copy for SQLite and the
/// `(account, value)` pairs to place in the secret store.
///
/// `previous` is the stored transport, used to resolve the placeholders that a
/// form sends back. `persistent` tells whether the secret store keeps values
/// after a restart.
fn strip_transport(
    server_id: &str,
    transport: &McpTransport,
    previous: Option<&McpTransport>,
    persistent: bool,
) -> StoreResult<StrippedTransport> {
    let mut out = StrippedCredentials::default();
    let transport = match transport {
        McpTransport::Stdio { command, args, env } => {
            let previous_args = match previous {
                Some(McpTransport::Stdio { args, .. }) => args.as_slice(),
                _ => &[],
            };
            let args = strip_args(server_id, args, previous_args, persistent, &mut out)?;
            let mut blanked = BTreeMap::new();
            for (k, v) in env {
                let (stored, secret) = split_secret_value(v);
                out.secrets.push((mcp_env_account(server_id, k), secret));
                blanked.insert(k.clone(), stored);
            }
            McpTransport::Stdio {
                command: command.clone(),
                args,
                env: blanked,
            }
        }
        McpTransport::Http { url, headers } => {
            let (safe_url, query_secret) = validate_and_strip_mcp_http_url(url)?;
            let (base, _) = split_query(&safe_url);
            // The entry with the plain name can hold the value for the old host: if
            // the keychain is out of reach now, or if another process that saves
            // the server at the same moment puts it back. So a value entered for a
            // new host gets an entry of its own. So does one of a new server while
            // the keychain is out of reach: an earlier server with the same id can
            // have left its value there.
            let is_new_host = match previous {
                Some(McpTransport::Http { url, .. }) => !is_same_origin(split_query(url).0, base),
                Some(McpTransport::Stdio { .. }) => true,
                None => !persistent,
            };
            let previous = match previous {
                Some(McpTransport::Http { url, headers }) => Some((split_query(url), headers)),
                _ => None,
            };
            let row_text = |value: &str, stored: Option<&str>| {
                if is_new_host && !value.is_empty() {
                    return new_marker().0;
                }
                stored
                    .filter(|stored| marker_id(stored).is_some())
                    .unwrap_or_default()
                    .to_owned()
            };

            let mut blanked = BTreeMap::new();
            for (k, v) in headers {
                let stored = previous
                    .as_ref()
                    .and_then(|(_, headers)| headers.get(k))
                    .map(String::as_str);
                let (missing, value) = split_secret_value(v);
                let text = if missing.is_empty() {
                    row_text(&value, stored)
                } else {
                    missing
                };
                let account = scoped_account(mcp_header_account(server_id, k), &text);
                out.secrets.push((account, value));
                blanked.insert(k.clone(), text);
            }
            let query = query_secret.map(|value| {
                let stored = previous.as_ref().and_then(|((_, query), _)| *query);
                let text = row_text(&value, stored);
                let account = scoped_account(mcp_url_query_account(server_id), &text);
                out.secrets.push((account, value));
                if text.is_empty() {
                    REDACTED_PLACEHOLDER.to_owned()
                } else {
                    text
                }
            });
            let previous_base = previous.as_ref().map(|((base, _), _)| *base);
            let base = strip_url_path(server_id, base, previous_base, persistent, &mut out)?;
            McpTransport::Http {
                url: match query {
                    Some(query) => format!("{base}?{query}"),
                    None => base,
                },
                headers: blanked,
            }
        }
    };
    Ok(StrippedTransport {
        transport,
        secrets: out.secrets,
        moved: out.moved,
    })
}

/// Stored arguments with placeholders instead of markers.
fn shown_args(stored: &[String]) -> Vec<String> {
    stored
        .iter()
        .enumerate()
        .map(|(index, arg)| show_marker(arg, &arg_placeholder(index)))
        .collect()
}

/// A stored transport as an edit form shows it, without any secret.
fn shown_transport(stored: &McpTransport) -> McpTransport {
    match stored {
        McpTransport::Stdio { command, args, env } => McpTransport::Stdio {
            command: command.clone(),
            args: shown_args(args),
            env: env.clone(),
        },
        McpTransport::Http { url, headers } => McpTransport::Http {
            url: show_marker(split_query(url).0, REDACTED_PLACEHOLDER)
                + if url.contains('?') { "?[REDACTED]" } else { "" },
            headers: headers.clone(),
        },
    }
    .redacted_for_ui()
}

/// Whether a stored transport holds a credential as plaintext, as rows from
/// earlier versions do.
fn has_plaintext_credential(server_id: &str, stored: &McpTransport) -> bool {
    strip_transport(server_id, &shown_transport(stored), Some(stored), true)
        .is_ok_and(|stripped| !stripped.moved.is_empty())
}

fn transport_accounts(server_id: &str, stored: &McpTransport) -> Vec<String> {
    match stored {
        McpTransport::Stdio { args, env, .. } => {
            let arg_accounts = args
                .iter()
                .filter_map(|arg| marker_id(arg))
                .map(|id| mcp_arg_account(server_id, id));
            env.keys()
                .map(|k| mcp_env_account(server_id, k))
                .chain(arg_accounts)
                .collect()
        }
        McpTransport::Http { url, headers } => {
            let mut accounts: Vec<String> = headers
                .iter()
                .map(|(k, stored)| scoped_account(mcp_header_account(server_id, k), stored))
                .collect();
            let (base, query) = split_query(url);
            if let Some(query) = query {
                accounts.push(scoped_account(mcp_url_query_account(server_id), query));
            }
            if let Some(id) = marker_id(base) {
                accounts.push(mcp_url_path_account(server_id, id));
            }
            accounts
        }
    }
}

/// Runs `change`, making SQLite overwrite replaced row content with zeros if
/// `enabled` instead of leaving it in free space.
fn with_secure_delete<T>(
    conn: &mut Connection,
    enabled: bool,
    change: impl FnOnce(&mut Connection) -> StoreResult<T>,
) -> StoreResult<T> {
    if !enabled {
        return change(conn);
    }
    // Restored afterwards rather than switched off, in case it was on already.
    let before: i64 = conn.query_row("PRAGMA secure_delete", [], |r| r.get(0))?;
    conn.query_row("PRAGMA secure_delete = ON", [], |_| Ok(()))?;
    let result = change(conn);
    let restore = if before == 2 {
        "PRAGMA secure_delete = FAST".to_owned()
    } else {
        format!("PRAGMA secure_delete = {before}")
    };
    if let Err(err) = conn.query_row(&restore, [], |_| Ok(())) {
        tracing::warn!(error = %err, "could not restore the SQLite secure_delete setting");
    }
    result
}

/// Outcome of [`Store::migrate_inline_mcp_credentials`], as server ids.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct McpCredentialMigration {
    /// Servers whose credentials now live only in the secret store.
    pub migrated: Vec<String>,
    /// Servers left unchanged, with credentials still in SQLite, because the
    /// secret store is volatile or rejected the write.
    pub deferred: Vec<String>,
    /// The write-ahead log could not be emptied, so it can still contain the old
    /// rows of `migrated` until a later checkpoint.
    pub old_rows_in_wal: bool,
}

/// Fails if an entry that the user saved for one server would be handed to
/// another. The edit form asks for it again before it saves; this holds for every
/// other caller too.
fn reject_kept_credentials(previous: &McpTransport, next: &McpTransport) -> StoreResult<()> {
    let kept = credentials_kept_for_other_server(&shown_transport(previous), next);
    if kept.is_empty() {
        return Ok(());
    }
    Err(StoreError::Core(CoreError::InvalidMcpConfig(format!(
        "credentials saved for one server are not used for another; enter these again or remove them: {}",
        kept.join(", ")
    ))))
}

enum SecretOp {
    Set(String, SecretKey),
    Delete(String),
    /// Keep the secret, but make sure it is not left in session memory only.
    Persist(String),
}

impl SecretOp {
    fn account(&self) -> &str {
        match self {
            Self::Set(account, _) | Self::Delete(account) | Self::Persist(account) => account,
        }
    }
}

/// A change of one server that [`Store::change_mcp_server`] carries out.
struct McpChange {
    ops: Vec<SecretOp>,
    /// Credentials whose only durable copy is the row that is replaced. The
    /// secret store must hold them persistently before that happens.
    moved: Vec<AccountSecret>,
    /// The new row content, empty for a deletion.
    transport_json: String,
}

/// Fails unless `secrets` returns every value of `moved` and will still do so
/// after a restart.
fn verify_moved(secrets: &dyn SecretStore, moved: &[AccountSecret]) -> StoreResult<()> {
    for (account, value) in moved {
        if secrets.is_session_only(account)
            || secrets.get(account)?.is_none_or(|s| s.expose() != value)
        {
            return Err(StoreError::SecretStore(format!(
                "`{account}` was not kept by the keychain"
            )));
        }
    }
    Ok(())
}

/// How to undo the changes made by [`apply_secret_ops`]. Dropping it keeps them.
enum SecretUndo<'a> {
    /// The store undoes its own changes because it cannot see prior values.
    Transaction(Box<dyn SecretTransaction + 'a>),
    /// Prior values to write back.
    PriorValues(&'a dyn SecretStore, Vec<(String, Option<SecretKey>)>),
}

impl SecretUndo<'_> {
    fn roll_back(self) -> RollbackOutcome {
        match self {
            Self::Transaction(transaction) => {
                transaction.rollback();
                RollbackOutcome::Restored
            }
            Self::PriorValues(secrets, prior) => rollback_secret_ops(secrets, prior),
        }
    }
}

/// Whether undoing secret changes brought back every earlier value.
#[derive(Clone, Copy, PartialEq, Eq)]
#[must_use]
enum RollbackOutcome {
    Restored,
    /// The keychain rejected an earlier value, so that it is gone.
    SecretLost,
}

impl RollbackOutcome {
    /// Adds to `err` that the user has to enter a secret again, if that is so.
    fn explain(self, err: StoreError) -> StoreError {
        match self {
            Self::Restored => err,
            Self::SecretLost => StoreError::SecretStore(format!(
                "{err}. A secret saved earlier for this server could not be put back into the keychain and is lost; edit the server and enter its secrets again"
            )),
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
                        return Err(rollback_secret_ops(secrets, rollback).explain(err.into()));
                    }
                };
                if let Err(err) = secrets.set(&account, &value) {
                    return Err(rollback_secret_ops(secrets, rollback).explain(err.into()));
                }
                rollback.push((account, prev));
            }
            SecretOp::Delete(account) => {
                let prev = match secrets.get(&account) {
                    Ok(prev) => prev,
                    Err(err) => {
                        return Err(rollback_secret_ops(secrets, rollback).explain(err.into()));
                    }
                };
                if let Err(err) = secrets.delete(&account) {
                    return Err(rollback_secret_ops(secrets, rollback).explain(err.into()));
                }
                rollback.push((account, prev));
            }
            SecretOp::Persist(account) => {
                // Nothing to undo: the change belongs to an earlier, committed save.
                if let Err(err) = secrets.persist_session_change(&account) {
                    return Err(rollback_secret_ops(secrets, rollback).explain(err.into()));
                }
            }
        }
    }
    Ok(SecretUndo::PriorValues(secrets, rollback))
}

/// Restores accounts modified by [`apply_secret_ops`] in reverse order.
/// Never logs secret values.
fn rollback_secret_ops(
    secrets: &dyn SecretStore,
    rollback: Vec<(String, Option<SecretKey>)>,
) -> RollbackOutcome {
    let mut outcome = RollbackOutcome::Restored;
    for (account, prev) in rollback.into_iter().rev() {
        let res = match &prev {
            Some(old_value) => secrets.set(&account, old_value),
            None => secrets.delete(&account),
        };
        if let Err(err) = res {
            tracing::warn!(
                account = %account,
                error = %err,
                "failed to roll back MCP secret mutation"
            );
            if prev.is_some() {
                outcome = RollbackOutcome::SecretLost;
            }
        }
    }
    outcome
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

/// Whether two transports are the same server, including their secret values. A
/// secret that could not be read is never the same as one that is known.
fn is_same_transport(left: &McpTransport, right: &McpTransport) -> StoreResult<bool> {
    Ok(match (left, right) {
        (
            McpTransport::Http { url, headers },
            McpTransport::Http {
                url: other_url,
                headers: other_headers,
            },
        ) => {
            headers == other_headers
                && validate_and_strip_mcp_http_url(url)?
                    == validate_and_strip_mcp_http_url(other_url)?
        }
        _ => left == right,
    })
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

/// Outcome of [`Store::list_mcp_servers_lenient`].
#[derive(Debug, Default)]
pub struct LenientMcpServers {
    /// Servers whose SQLite rows were parsed (any individual secret-store lookup
    /// failure is left empty rather than aborting the remaining entries).
    pub servers: Vec<McpServerConfig>,
    /// `true` if any row could not be decoded or any secret-store lookup failed.
    pub had_errors: bool,
}

/// MCP server configurations. Secret values are stripped before anything touches
/// SQLite and are kept in the [`shale_core::SecretStore`] under
/// `mcp:<id>:env:<KEY>`, `mcp:<id>:header:<KEY>`, `mcp:<id>:url:query`,
/// `mcp:<id>:arg:<credential id>` and `mcp:<id>:url:path:<credential id>`.
///
/// Every env and header value is treated as secret. Credentials in `args` and
/// URL paths are recognised heuristically (see [`shale_core::mcp_credentials`]).
/// `command` is stored as is and must not contain credentials.
impl Store {
    /// Lists MCP servers with secret values rehydrated from the secret store.
    ///
    /// A secret that the store does not hold (for example because the session
    /// runs without the OS keychain) stays recognizable: env and header keys keep
    /// an empty value, a URL keeps its `[REDACTED]` markers, and an argument keeps
    /// its placeholder, which `shale-mcp` refuses to connect with. Passing the
    /// config back to [`Self::upsert_mcp_server`] leaves that secret alone.
    ///
    /// The value of an env or header key is `[REDACTED]` if a library file named the key
    /// and nobody has entered a value yet.
    pub fn list_mcp_servers(&self) -> StoreResult<Vec<McpServerConfig>> {
        let rows = self.read_mcp_server_rows()?;
        rows.into_iter()
            .map(|(id, name, json, enabled, timeout)| {
                self.rehydrate_mcp_inner(id, name, &json, enabled, timeout, false)
                    .map(|(server, _)| server)
            })
            .collect()
    }

    /// Best-effort variant of [`Self::list_mcp_servers`] used for request-snapshot
    /// credential scrubbing: continues past per-secret keychain read failures or
    /// corrupt rows so one unreadable server never disables scrubbing for the rest.
    pub fn list_mcp_servers_lenient(&self) -> StoreResult<LenientMcpServers> {
        let rows = self.read_mcp_server_rows()?;
        let mut out = LenientMcpServers::default();
        for (id, name, json, enabled, timeout) in rows {
            match self.rehydrate_mcp_inner(id.clone(), name, &json, enabled, timeout, true) {
                Ok((server, had_secret_error)) => {
                    out.had_errors |= had_secret_error;
                    out.servers.push(server);
                }
                Err(err) => {
                    tracing::warn!(
                        server_id = %id,
                        error = %err,
                        "skipping unreadable MCP server row during request snapshot scrubbing"
                    );
                    out.had_errors = true;
                }
            }
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn read_mcp_server_rows(
        &self,
    ) -> StoreResult<Vec<(String, String, String, bool, Option<i64>)>> {
        self.with_read_conn(|conn| {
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
        })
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
        self.rehydrate_mcp_inner(id, name, &json, enabled, timeout, false)
            .map(|(server, _)| server)
    }

    fn rehydrate_mcp_inner(
        &self,
        id: String,
        name: String,
        json: &str,
        enabled: bool,
        tool_timeout_secs: Option<i64>,
        lenient: bool,
    ) -> StoreResult<(McpServerConfig, bool)> {
        let mut transport: McpTransport = parse_json("mcp transport", json)?;
        let secrets = self.secrets();
        let mut had_secret_error = false;
        let mut fetch = |account: String| -> StoreResult<String> {
            match secrets.get(&account) {
                Ok(opt) => Ok(opt.map(|s| s.expose().to_owned()).unwrap_or_default()),
                Err(err) if lenient => {
                    tracing::warn!(
                        server_id = %id,
                        account = %account,
                        error = %err,
                        "could not read MCP secret during request snapshot scrubbing"
                    );
                    had_secret_error = true;
                    Ok(String::new())
                }
                Err(err) => Err(err.into()),
            }
        };
        // Leaves the marker of a value that was never entered.
        let mut fill = |value: &mut String, account: String| -> StoreResult<()> {
            if value != REDACTED_PLACEHOLDER {
                *value = fetch(account)?;
            }
            Ok(())
        };
        match &mut transport {
            McpTransport::Stdio { args, env, .. } => {
                for (k, v) in env.iter_mut() {
                    fill(v, mcp_env_account(&id, k))?;
                }
                for (index, arg) in args.iter_mut().enumerate() {
                    if let Some(credential) = marker_id(arg) {
                        let value = fetch(mcp_arg_account(&id, credential))?;
                        *arg = if !value.is_empty() && fits_marker(arg, &value) {
                            value
                        } else {
                            show_marker(arg, &arg_placeholder(index))
                        };
                    }
                }
            }
            McpTransport::Http { url, headers } => {
                for (k, v) in headers.iter_mut() {
                    let account = scoped_account(mcp_header_account(&id, k), v);
                    fill(v, account)?;
                }
                let (stored_base, stored_query) = split_query(url);
                let mut base = stored_base.to_owned();
                if let Some(credential) = marker_id(stored_base) {
                    let value = fetch(mcp_url_path_account(&id, credential))?;
                    base = if !value.is_empty() && fits_marker(stored_base, &value) {
                        value
                    } else {
                        show_marker(stored_base, REDACTED_PLACEHOLDER)
                    };
                }
                *url = match stored_query {
                    // Only a marker stands for a saved query.
                    Some(stored)
                        if stored != REDACTED_PLACEHOLDER && marker_id(stored).is_none() =>
                    {
                        format!("{base}?{stored}")
                    }
                    Some(stored) => {
                        let query = fetch(scoped_account(mcp_url_query_account(&id), stored))?;
                        // Otherwise keep the marker. Without it, saving the server
                        // again would look like the user removed the query.
                        if query.is_empty() {
                            format!("{base}?{REDACTED_PLACEHOLDER}")
                        } else {
                            format!("{base}?{query}")
                        }
                    }
                    None => base,
                };
            }
        }
        Ok((
            McpServerConfig {
                id,
                name,
                transport,
                enabled,
                tool_timeout_secs: tool_timeout_secs
                    .and_then(|v| u64::try_from(v).ok())
                    .map(|v| v.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)),
            },
            had_secret_error,
        ))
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
            let transport: McpTransport = parse_json("mcp transport", &json)?;
            if !has_plaintext_credential(&id, &transport) {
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
        if !outcome.migrated.is_empty() {
            // Until the next checkpoint, the old rows remain in the WAL.
            match checkpoint_store_wal(self) {
                Ok(report) if report.busy == 0 => {}
                Ok(_) => {
                    outcome.old_rows_in_wal = true;
                    tracing::warn!(
                        "WAL checkpoint after MCP credential migration was blocked by another reader or writer"
                    );
                }
                Err(err) => {
                    outcome.old_rows_in_wal = true;
                    tracing::warn!(error = %err, "WAL checkpoint after MCP credential migration failed");
                }
            }
        }
        Ok(outcome)
    }

    fn migrate_inline_credentials_of(&self, id: &str) -> StoreResult<()> {
        let plan = |previous: Option<&McpTransport>| {
            // The server may have been edited or deleted since it was listed.
            let Some(previous) = previous else {
                return Ok(None);
            };
            let stripped = strip_transport(id, &shown_transport(previous), Some(previous), true)?;
            Ok(Some(McpChange {
                ops: stripped
                    .moved
                    .iter()
                    .map(|(account, value)| {
                        SecretOp::Set(account.clone(), SecretKey::new(value.clone()))
                    })
                    .collect(),
                moved: stripped.moved,
                transport_json: serde_json::to_string(&stripped.transport)?,
            }))
        };
        self.change_mcp_server(id, plan, |tx, transport_json| {
            tx.execute(
                "UPDATE mcp_servers SET transport_json = ?2 WHERE id = ?1",
                params![id, transport_json],
            )?;
            Ok(())
        })
        .map(drop)
    }

    /// Inserts or updates an MCP server. Secret values (env values, HTTP header
    /// values, HTTP URL query strings, and credentials recognised in args or the
    /// URL path) go to the secret store; SQLite receives the redacted transport.
    ///
    /// Existing keychain secrets are preserved when an update carries the empty
    /// values and placeholders of [`McpServerConfig::redacted_for_ui`]. A masked
    /// argument may move, but editing its flag or the text around its placeholder
    /// is an error because the stored value no longer applies. So is keeping any
    /// secret while the server becomes another one, see
    /// [`shale_core::mcp_credentials::is_other_server`]. Removing a key or
    /// deleting the server deletes its corresponding secret-store entry.
    ///
    /// A preserved secret that the OS keychain rejected earlier in this session
    /// is written again, so success means that no secret is left behind in memory
    /// while the keychain is in use, unless the user declined to create a keyring.
    /// [`Self::mcp_server_has_session_only_secret`] tells those cases apart.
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
                        && is_same_transport(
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
        let persisted_timeout = server.tool_timeout_secs.and_then(|secs| {
            i64::try_from(secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS)).ok()
        });

        let plan = |previous: Option<&McpTransport>| {
            if previous.is_some() && !replace_existing {
                return Ok(None);
            }
            if let Some(previous) = previous {
                reject_kept_credentials(previous, &server.transport)?;
            }
            // Without a previous row, as for every import, a placeholder is an
            // error: it must not resolve to a credential of another server.
            let StrippedTransport {
                mut transport,
                secrets,
                moved,
            } = strip_transport(
                &server.id,
                &server.transport,
                previous,
                self.secrets().is_persistent(),
            )?;
            if let Some(previous) = previous {
                keep_missing_markers(&server.id, previous, &mut transport, |account| {
                    secrets
                        .iter()
                        .any(|(entered, value)| entered == account && !value.is_empty())
                });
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
            Ok(Some(McpChange {
                ops,
                moved,
                transport_json: serde_json::to_string(&transport)?,
            }))
        };
        self.change_mcp_server(&server.id, plan, |tx, transport_json| {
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

    /// Whether a secret of the stored MCP server `id` is held in memory only and
    /// will be lost on restart.
    pub fn mcp_server_has_session_only_secret(&self, id: &str) -> StoreResult<bool> {
        let Some(json) = self.with_read_conn(|conn| stored_transport_json(conn, id))? else {
            return Ok(false);
        };
        let transport: McpTransport = parse_json("mcp transport", &json)?;
        Ok(transport_accounts(id, &transport)
            .iter()
            .any(|account| self.secrets().is_session_only(account)))
    }

    /// Changes the secrets and then the row of MCP server `id`, or neither.
    ///
    /// `plan` derives the change from the stored transport; `None` means there is
    /// nothing to do, and the result is then `false`. It may run more than once.
    ///
    /// Keychain calls can wait on an OS prompt, so they (and undoing them) run
    /// without the database connection: chat messages can still be saved. The
    /// row is therefore checked again before it is written, and the change starts
    /// over if another process replaced it in the meantime.
    fn change_mcp_server(
        &self,
        id: &str,
        plan: impl Fn(Option<&McpTransport>) -> StoreResult<Option<McpChange>>,
        write_row: impl Fn(&Transaction<'_>, &str) -> StoreResult<()>,
    ) -> StoreResult<bool> {
        let _changes = self
            .mcp_change_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let secrets = self.secrets().as_ref();
        // Accounts of rows that another process replaced while this one changed
        // secrets. Undoing may have brought back values that it had deleted.
        let mut outdated: Vec<String> = Vec::new();
        loop {
            let previous = self.with_conn(|conn| stored_transport_json(conn, id))?;
            let transport: Option<McpTransport> = previous
                .as_deref()
                .map(|json| parse_json("mcp transport", json))
                .transpose()?;
            let current_accounts = transport
                .as_ref()
                .map_or_else(Vec::new, |t| transport_accounts(id, t));
            let change = plan(transport.as_ref())?;
            let mut ops = Vec::new();
            let mut moved = Vec::new();
            let mut transport_json = None;
            if let Some(change) = change {
                ops = change.ops;
                moved = change.moved;
                transport_json = Some(change.transport_json);
            }
            for account in &outdated {
                if !current_accounts.contains(account)
                    && !ops.iter().any(|op| op.account() == account)
                {
                    ops.push(SecretOp::Delete(account.clone()));
                }
            }

            if ops.is_empty() && transport_json.is_none() {
                return Ok(false);
            }
            let undo = apply_secret_ops(secrets, ops)?;
            let Some(transport_json) = transport_json else {
                return Ok(false);
            };
            let replaces_plaintext = transport
                .as_ref()
                .is_some_and(|t| has_plaintext_credential(id, t));
            let written = verify_moved(secrets, &moved).and_then(|()| {
                self.with_conn(|conn| {
                    with_secure_delete(conn, replaces_plaintext, |conn| {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        if stored_transport_json(&tx, id)? != previous {
                            return Ok(false);
                        }
                        write_row(&tx, &transport_json)?;
                        tx.commit()?;
                        Ok(true)
                    })
                })
            });
            match written {
                Ok(true) => return Ok(true),
                Ok(false) => {
                    if undo.roll_back() == RollbackOutcome::SecretLost {
                        return Err(RollbackOutcome::SecretLost.explain(StoreError::SecretStore(
                            "the server was changed by another Shale process".into(),
                        )));
                    }
                    outdated.extend(current_accounts);
                }
                Err(err) => return Err(undo.roll_back().explain(err)),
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
        let plan = |previous: Option<&McpTransport>| {
            Ok(previous.map(|transport| McpChange {
                ops: transport_accounts(id, transport)
                    .into_iter()
                    .map(SecretOp::Delete)
                    .collect(),
                moved: Vec::new(),
                transport_json: String::new(),
            }))
        };
        self.change_mcp_server(id, plan, |tx, _| {
            tx.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
            // A server added later under the same id must not inherit the entry.
            forget_paused_server(tx, id)
        })
    }
}

/// Setting that holds the [`McpOAuthIndex`] of MCP server `server_id`.
fn mcp_oauth_index_key(server_id: &str) -> String {
    format!("mcp.oauth_index:{server_id}")
}

fn index_error(action: &str, err: StoreError) -> CoreError {
    CoreError::InvalidMcpConfig(format!("could not {action} the sign-in index: {err}"))
}

/// Kept in `app_settings`, like the names of env vars and headers in
/// `mcp_servers`: it names keychain entries and holds no secret.
impl McpOAuthIndexStore for Store {
    fn load_mcp_oauth_index(&self, server_id: &str) -> CoreResult<McpOAuthIndex> {
        self.get_setting_json(&mcp_oauth_index_key(server_id))
            .map(Option::unwrap_or_default)
            .map_err(|err| index_error("read", err))
    }

    fn save_mcp_oauth_index(&self, server_id: &str, index: &McpOAuthIndex) -> CoreResult<()> {
        let key = mcp_oauth_index_key(server_id);
        let saved = if *index == McpOAuthIndex::default() {
            self.delete_setting(&key).map(|_| ())
        } else {
            self.set_setting_json(&key, index)
        };
        saved.map_err(|err| index_error("save", err))
    }
}
