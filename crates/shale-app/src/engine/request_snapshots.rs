//! Capturing, sanitizing, persisting, and loading per-message provider request snapshots.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use serde_json::Value;
use shale_core::mcp_credentials::{arg_credentials, url_path_credentials};
use shale_core::{
    ConversationId, CoreEvent, McpOAuthIndexStore, McpTransport, MessageId, MessageRequestSnapshot,
    ProviderKind, RequestAttachmentSnapshot, RequestMessageSnapshot, RequestRoundSnapshot,
    RequestToolCallSnapshot, RequestToolSnapshot, Role, SecretKey, SecretStore, WindowId,
};
use shale_providers::{ChatRequest, read_api_key_with};
use shale_store::Store;
use tokio::sync::Mutex as AsyncMutex;

use super::EngineState;
use super::providers::resolve_env_api_key_with;

const ALLOWED_MCP_HOST_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PATHEXT",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "SYSTEMDRIVE",
    "WINDIR",
];

const SAFE_HTTP_HEADERS_LOWER: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "cache-control",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "date",
    "etag",
    "host",
    "if-modified-since",
    "if-none-match",
    "origin",
    "pragma",
    "range",
    "referer",
    "user-agent",
    "vary",
];

/// In-memory index of active provider, web-search, and MCP secrets observed during this
/// session so snapshot scrubbing never triggers redundant OS keychain reads on every turn.
#[derive(Default)]
pub(super) struct KnownSnapshotSecrets {
    /// Bumped whenever remembered provider secrets are cleared wholesale (e.g. late keychain upgrade).
    provider_clear_generation: u64,
    /// Bumped whenever provider keychain hydration is invalidated so in-flight scans cannot
    /// falsely mark `providers_hydrated = true` after new/unremembered accounts appear.
    provider_hydration_generation: u64,
    /// Per-account revision bumped on explicit provider secret updates (`remember`/`forget`)
    /// and lazy hydration inserts.
    provider_account_revisions: HashMap<String, u64>,
    /// Active provider secrets from `SecretStore`, keyed by `keychain_account`.
    providers: HashMap<String, SecretKey>,
    /// Active provider secrets resolved from environment variables.
    provider_env: HashMap<String, SecretKey>,
    /// Whether unremembered configured provider keychain accounts have been lazily hydrated
    /// for snapshot scrubbing without keychain errors.
    providers_hydrated: bool,
    /// Whether `provider_env` has been populated from all configured providers and built-in kinds.
    provider_env_hydrated: bool,
    /// Active web-search backend secrets, keyed by backend keychain account.
    web_search: HashMap<String, SecretKey>,
    /// Generation counter bumped whenever MCP server/OAuth config or sign-in changes.
    mcp_generation: u64,
    /// Cached MCP transport and OAuth secrets (`None` until hydrated or after invalidation).
    mcp_secrets: Option<Vec<SecretKey>>,
}

/// Snapshot of known provider secret state taken before a blocking provider scan so
/// reconciliation neither duplicates keychain reads nor clobbers concurrent updates.
pub(super) struct ProviderSecretHydrationSnapshot {
    clear_generation: u64,
    hydration_generation: u64,
    account_revisions: HashMap<String, u64>,
    remembered_accounts: HashSet<String>,
    provider_env_hydrated: bool,
}

impl EngineState {
    pub(super) fn remember_provider_secret(&self, account: String, secret: SecretKey) {
        if secret.is_empty() {
            return;
        }
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rev = known
            .provider_account_revisions
            .entry(account.clone())
            .or_insert(0);
        *rev = rev.wrapping_add(1);
        known.providers.insert(account, secret);
    }

    /// Records a secret read during `resolve_provider_client` unless the account was
    /// explicitly updated or cleared while the blocking read was in flight.
    pub(super) fn remember_provider_secret_if_revision(
        &self,
        account: String,
        secret: SecretKey,
        expected_clear_gen: u64,
        expected_rev: u64,
    ) {
        if secret.is_empty() {
            return;
        }
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if known.provider_clear_generation != expected_clear_gen {
            return;
        }
        let current_rev = known
            .provider_account_revisions
            .get(&account)
            .copied()
            .unwrap_or(0);
        if current_rev != expected_rev {
            return;
        }
        known
            .provider_account_revisions
            .insert(account.clone(), current_rev.wrapping_add(1));
        known.providers.insert(account, secret);
    }

    pub(super) fn remember_provider_env_secret(&self, account: String, secret: SecretKey) {
        if secret.is_empty() {
            return;
        }
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.provider_env.insert(account, secret);
    }

    pub(super) fn forget_provider_secret(&self, account: &str) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rev = known
            .provider_account_revisions
            .entry(account.to_owned())
            .or_insert(0);
        *rev = rev.wrapping_add(1);
        known.providers.remove(account);
    }

    pub(super) fn clear_remembered_provider_secrets(&self) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.provider_clear_generation = known.provider_clear_generation.wrapping_add(1);
        known.provider_hydration_generation = known.provider_hydration_generation.wrapping_add(1);
        known.providers.clear();
        known.providers_hydrated = false;
    }

    pub(super) fn invalidate_provider_snapshot_hydration(&self) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.provider_hydration_generation = known.provider_hydration_generation.wrapping_add(1);
        known.providers_hydrated = false;
    }

    pub(super) fn mark_provider_secret_dirty_if_unremembered(&self, account: &str) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !known.providers.contains_key(account) {
            known.provider_hydration_generation =
                known.provider_hydration_generation.wrapping_add(1);
            known.providers_hydrated = false;
        }
    }

    pub(super) fn provider_account_revision(&self, account: &str) -> (u64, u64) {
        let known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            known.provider_clear_generation,
            known
                .provider_account_revisions
                .get(account)
                .copied()
                .unwrap_or(0),
        )
    }

    pub(super) fn provider_secret_hydration_snapshot(&self) -> ProviderSecretHydrationSnapshot {
        let known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ProviderSecretHydrationSnapshot {
            clear_generation: known.provider_clear_generation,
            hydration_generation: known.provider_hydration_generation,
            account_revisions: known.provider_account_revisions.clone(),
            remembered_accounts: known.providers.keys().cloned().collect(),
            provider_env_hydrated: known.provider_env_hydrated,
        }
    }

    /// Reconciles provider status observed by `emit_providers_updated` (without reading secret
    /// values via `SecretStore::get`), updating in-process env secrets, pruning removed accounts,
    /// and marking lazy keychain hydration dirty whenever any configured/unreadable account is
    /// not yet remembered.
    pub(super) fn reconcile_provider_snapshot_status(
        &self,
        snapshot: &ProviderSecretHydrationSnapshot,
        keep_keychain_accounts: &HashSet<String>,
        env_secrets: HashMap<String, SecretKey>,
    ) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let KnownSnapshotSecrets {
            provider_clear_generation,
            provider_hydration_generation,
            provider_account_revisions,
            providers,
            provider_env,
            providers_hydrated,
            provider_env_hydrated,
            ..
        } = &mut *known;
        *provider_env = env_secrets
            .into_iter()
            .filter(|(_, key)| !key.is_empty())
            .collect();
        *provider_env_hydrated = true;
        if *provider_clear_generation != snapshot.clear_generation {
            return;
        }
        providers.retain(|account, _| {
            keep_keychain_accounts.contains(account)
                || provider_account_revisions
                    .get(account)
                    .copied()
                    .unwrap_or(0)
                    != snapshot
                        .account_revisions
                        .get(account)
                        .copied()
                        .unwrap_or(0)
        });
        if keep_keychain_accounts
            .iter()
            .any(|account| !providers.contains_key(account))
        {
            *providers_hydrated = false;
            *provider_hydration_generation = provider_hydration_generation.wrapping_add(1);
        }
    }

    pub(super) fn replace_web_search_secrets(&self, entries: Vec<(String, SecretKey)>) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.web_search = entries
            .into_iter()
            .filter(|(_, key)| !key.is_empty())
            .collect();
    }

    pub(super) fn invalidate_mcp_snapshot_secrets(&self) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.mcp_generation = known.mcp_generation.wrapping_add(1);
        known.mcp_secrets = None;
    }

    pub(super) fn in_memory_snapshot_secrets(&self) -> Vec<SecretKey> {
        let mut secrets = self.cached_provider_secrets();
        let known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        secrets.extend(known.providers.values().cloned());
        secrets.extend(known.provider_env.values().cloned());
        secrets.extend(known.web_search.values().cloned());
        if let Some(mcp) = &known.mcp_secrets {
            secrets.extend(mcp.iter().cloned());
        }
        secrets
    }
}

fn push_secret_if_usable(out: &mut Vec<SecretKey>, value: &str) {
    let trimmed = value.trim();
    if !trimmed.is_empty() && !trimmed.starts_with("[REDACTED") {
        out.push(SecretKey::new(trimmed));
    }
}

fn is_allowed_mcp_host_var(name: &str) -> bool {
    let upper = if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    };
    if cfg!(windows) && upper == "USERNAME" {
        // Servers on Windows also use USERNAME for logins.
        return false;
    }
    ALLOWED_MCP_HOST_VARS.contains(&upper.as_str())
        || (cfg!(unix) && upper == "USERNAME")
        || upper.starts_with("LC_")
        || upper.starts_with("XDG_")
}

fn percent_decode_query_value(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut changed = false;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                changed = true;
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo)
                    && let Ok(byte) = u8::try_from((h << 4) | l)
                {
                    out.push(byte);
                    changed = true;
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    changed.then(|| String::from_utf8_lossy(&out).into_owned())
}

fn push_url_query_secrets(out: &mut Vec<SecretKey>, url: &str) {
    let Some((_, rest)) = url.split_once('?') else {
        return;
    };
    let query = rest.split_once('#').map_or(rest, |(q, _)| q);
    for pair in query.split('&') {
        let value = pair.split_once('=').map_or(pair, |(_, v)| v);
        push_secret_if_usable(out, value);
        if let Some(decoded) = percent_decode_query_value(value) {
            push_secret_if_usable(out, &decoded);
        }
    }
}

fn push_oauth_json_secrets(out: &mut Vec<SecretKey>, raw_json: &str, is_token_record: bool) {
    let Ok(value) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    if is_token_record {
        if let Some(token) = value.get("access_token").and_then(Value::as_str) {
            push_secret_if_usable(out, token);
        }
        if let Some(token) = value.get("refresh_token").and_then(Value::as_str) {
            push_secret_if_usable(out, token);
        }
        if let Some(secret) = value
            .get("client")
            .and_then(|c| c.get("secret"))
            .and_then(Value::as_str)
        {
            push_secret_if_usable(out, secret);
        }
    } else if let Some(secret) = value.get("secret").and_then(Value::as_str) {
        push_secret_if_usable(out, secret);
    }
}

fn collect_mcp_secrets(store: &Store) -> (Vec<SecretKey>, bool) {
    let listed = match store.list_mcp_servers_lenient() {
        Ok(listed) => listed,
        Err(err) => {
            tracing::warn!(error = %err, "could not list MCP servers for request snapshot scrubbing");
            return (Vec::new(), true);
        }
    };
    let mut had_errors = listed.had_errors;
    let mut out = Vec::new();
    let secrets = store.secrets();
    for server in listed.servers {
        match &server.transport {
            McpTransport::Stdio { args, env, .. } => {
                for (key, value) in env {
                    if !is_allowed_mcp_host_var(key) {
                        push_secret_if_usable(&mut out, value);
                    }
                }
                for cred in arg_credentials(args) {
                    push_secret_if_usable(&mut out, &cred);
                }
            }
            McpTransport::Http { url, headers } => {
                for (key, value) in headers {
                    let lower = key.to_ascii_lowercase();
                    if !SAFE_HTTP_HEADERS_LOWER.contains(&lower.as_str()) {
                        push_secret_if_usable(&mut out, value);
                    }
                }
                for cred in url_path_credentials(url.trim()) {
                    push_secret_if_usable(&mut out, &cred);
                }
                push_url_query_secrets(&mut out, url.trim());
            }
        }
        match store.load_mcp_oauth_index(&server.id) {
            Ok(index) => {
                let mut issuers: BTreeSet<String> = index.issuers.into_iter().collect();
                if let Some(active) = index.active_issuer {
                    issuers.insert(active);
                }
                for issuer in issuers {
                    let token_account = format!("mcp:{}:oauth:tokens:{issuer}", server.id);
                    match secrets.get(&token_account) {
                        Ok(Some(raw)) => push_oauth_json_secrets(&mut out, raw.expose(), true),
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                server_id = %server.id,
                                account = %token_account,
                                error = %err,
                                "could not read MCP OAuth token secret for request snapshot scrubbing"
                            );
                            had_errors = true;
                        }
                    }
                    let client_account = format!("mcp:{}:oauth:client:{issuer}", server.id);
                    match secrets.get(&client_account) {
                        Ok(Some(raw)) => push_oauth_json_secrets(&mut out, raw.expose(), false),
                        Ok(None) => {}
                        Err(err) => {
                            tracing::warn!(
                                server_id = %server.id,
                                account = %client_account,
                                error = %err,
                                "could not read MCP OAuth client secret for request snapshot scrubbing"
                            );
                            had_errors = true;
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    server_id = %server.id,
                    error = %err,
                    "could not read MCP OAuth index for request snapshot scrubbing"
                );
                had_errors = true;
            }
        }
    }
    (out, had_errors)
}

/// Captures built-in provider env vars for kinds without a persisted card
/// (fallback `DefaultKind` providers) purely in-process with zero keychain reads.
pub(super) fn collect_default_kind_env_secrets_with<F>(
    env_secrets: &mut HashMap<String, SecretKey>,
    env_lookup: &F,
) where
    F: Fn(&str) -> Option<String>,
{
    for &kind in ProviderKind::ALL {
        let acct = kind.default_keychain_account();
        if !env_secrets.contains_key(acct)
            && let Some(env_var) = kind.env_var_name()
            && let Some(key) = read_api_key_with(env_var, env_lookup)
            && !key.is_empty()
        {
            env_secrets.insert(acct.to_owned(), key);
        }
    }
}

struct HydratedProviderSecrets {
    keychain: Vec<(String, SecretKey)>,
    env_secrets: Option<HashMap<String, SecretKey>>,
    had_errors: bool,
}

fn collect_provider_secrets_with_env_lookup<F>(
    store: &Store,
    secrets: &dyn SecretStore,
    remembered_accounts: &HashSet<String>,
    collect_env: bool,
    env_lookup: F,
) -> HydratedProviderSecrets
where
    F: Fn(&str) -> Option<String>,
{
    let providers = match store.list_provider_configs() {
        Ok(providers) => providers,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "could not list provider configs for request snapshot scrubbing"
            );
            return HydratedProviderSecrets {
                keychain: Vec::new(),
                env_secrets: None,
                had_errors: true,
            };
        }
    };

    let env_secrets = collect_env.then(|| {
        let mut envs = HashMap::new();
        for cfg in &providers {
            if let Some(key) = resolve_env_api_key_with(cfg, &env_lookup)
                && !key.is_empty()
            {
                envs.insert(cfg.keychain_account.clone(), key);
            }
        }
        collect_default_kind_env_secrets_with(&mut envs, &env_lookup);
        envs
    });

    let mut had_errors = false;
    let mut visited_accounts = HashSet::new();
    let mut keychain = Vec::new();
    for cfg in &providers {
        if remembered_accounts.contains(&cfg.keychain_account)
            || !visited_accounts.insert(cfg.keychain_account.clone())
        {
            continue;
        }
        if secrets.may_miss_saved_secret(&cfg.keychain_account) {
            had_errors = true;
        }
        match secrets.has(&cfg.keychain_account) {
            Ok(true) => match secrets.get(&cfg.keychain_account) {
                Ok(Some(key)) if !key.is_empty() => {
                    keychain.push((cfg.keychain_account.clone(), key));
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        provider_id = %cfg.id,
                        error = %err,
                        "could not hydrate saved API key for request snapshot scrubbing"
                    );
                    had_errors = true;
                }
            },
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(
                    provider_id = %cfg.id,
                    error = %err,
                    "could not check saved API key for request snapshot scrubbing"
                );
                had_errors = true;
            }
        }
    }

    HydratedProviderSecrets {
        keychain,
        env_secrets,
        had_errors,
    }
}

fn reconcile_hydrated_provider_secrets(
    known: &mut KnownSnapshotSecrets,
    snapshot: &ProviderSecretHydrationSnapshot,
    hydrated: HydratedProviderSecrets,
) {
    let KnownSnapshotSecrets {
        provider_clear_generation,
        provider_hydration_generation,
        provider_account_revisions,
        providers,
        provider_env,
        providers_hydrated,
        provider_env_hydrated,
        ..
    } = known;

    if let Some(env_secrets) = hydrated.env_secrets
        && !*provider_env_hydrated
    {
        provider_env.extend(env_secrets.into_iter().filter(|(_, key)| !key.is_empty()));
        *provider_env_hydrated = true;
    }

    if *provider_clear_generation != snapshot.clear_generation {
        return;
    }

    for (account, secret) in hydrated.keychain {
        if secret.is_empty() {
            continue;
        }
        let current_rev = provider_account_revisions
            .get(&account)
            .copied()
            .unwrap_or(0);
        let snapshot_rev = snapshot
            .account_revisions
            .get(&account)
            .copied()
            .unwrap_or(0);
        if current_rev == snapshot_rev {
            provider_account_revisions.insert(account.clone(), current_rev.wrapping_add(1));
            providers.insert(account, secret);
        }
    }

    if !hydrated.had_errors && *provider_hydration_generation == snapshot.hydration_generation {
        *providers_hydrated = true;
    }
}

/// Collects active provider, web-search, and MCP/OAuth secrets for exact-value snapshot scrubbing.
///
/// Unremembered configured provider keychain accounts and MCP/OAuth secrets are hydrated lazily
/// on the first snapshot capture (and after invalidation) so background startup refreshes never
/// call `SecretStore::get`.
pub(super) async fn collect_snapshot_secrets(state: &Arc<EngineState>) -> Vec<SecretKey> {
    collect_snapshot_secrets_with_env_lookup(state, |name| std::env::var(name).ok()).await
}

pub(super) async fn collect_snapshot_secrets_with_env_lookup<F>(
    state: &Arc<EngineState>,
    env_lookup: F,
) -> Vec<SecretKey>
where
    F: Fn(&str) -> Option<String> + Send + Sync + 'static,
{
    let mut secrets = Vec::new();
    let (provider_snapshot, mcp_to_load) = {
        let known = state
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let provider_snapshot =
            (!known.providers_hydrated).then(|| ProviderSecretHydrationSnapshot {
                clear_generation: known.provider_clear_generation,
                hydration_generation: known.provider_hydration_generation,
                account_revisions: known.provider_account_revisions.clone(),
                remembered_accounts: known.providers.keys().cloned().collect(),
                provider_env_hydrated: known.provider_env_hydrated,
            });
        let mcp_to_load = known.mcp_secrets.is_none().then_some(known.mcp_generation);
        if provider_snapshot.is_none() && mcp_to_load.is_none() {
            secrets.extend(known.providers.values().cloned());
            secrets.extend(known.provider_env.values().cloned());
            secrets.extend(known.web_search.values().cloned());
            if let Some(mcp) = &known.mcp_secrets {
                secrets.extend(mcp.iter().cloned());
            }
        }
        (provider_snapshot, mcp_to_load)
    };
    if provider_snapshot.is_none() && mcp_to_load.is_none() {
        secrets.extend(state.cached_provider_secrets());
        return secrets;
    }

    let store = Arc::clone(&state.store);
    let secret_store = Arc::clone(&state.secrets);
    let provider_task_inputs = provider_snapshot.as_ref().map(|snap| {
        (
            snap.remembered_accounts.clone(),
            !snap.provider_env_hydrated,
        )
    });
    let load_mcp = mcp_to_load.is_some();

    let mut extra_mcp_secrets = Vec::new();
    match tokio::task::spawn_blocking(move || {
        let hydrated_providers = provider_task_inputs.map(|(remembered, collect_env)| {
            collect_provider_secrets_with_env_lookup(
                &store,
                secret_store.as_ref(),
                &remembered,
                collect_env,
                env_lookup,
            )
        });
        let hydrated_mcp = load_mcp.then(|| collect_mcp_secrets(&store));
        (hydrated_providers, hydrated_mcp)
    })
    .await
    {
        Ok((hydrated_providers, hydrated_mcp)) => {
            {
                let mut known = state
                    .known_snapshot_secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let (Some(snap), Some(hydrated)) = (&provider_snapshot, hydrated_providers) {
                    reconcile_hydrated_provider_secrets(&mut known, snap, hydrated);
                }
                if let (Some(mcp_gen), Some((mcp_secrets, had_errors))) =
                    (mcp_to_load, hydrated_mcp)
                {
                    if !had_errors && known.mcp_generation == mcp_gen {
                        known.mcp_secrets = Some(mcp_secrets);
                    } else {
                        extra_mcp_secrets = mcp_secrets;
                    }
                }
                secrets.extend(known.providers.values().cloned());
                secrets.extend(known.provider_env.values().cloned());
                secrets.extend(known.web_search.values().cloned());
                if let Some(mcp) = &known.mcp_secrets {
                    secrets.extend(mcp.iter().cloned());
                }
            }
            secrets.extend(state.cached_provider_secrets());
            secrets.extend(extra_mcp_secrets);
            secrets
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "secret hydration task failed during snapshot capture"
            );
            state.in_memory_snapshot_secrets()
        }
    }
}

/// Combines `params.system_prompt` and any non-blank `Role::System` messages,
/// matching `shale_providers`' wire-level system prompt composition.
fn combined_system_prompt(chat_req: &ChatRequest) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(sp) = chat_req.params.system_prompt.as_deref()
        && !sp.trim().is_empty()
    {
        parts.push(sp);
    }
    for msg in &chat_req.messages {
        if msg.role == Role::System && !msg.content.trim().is_empty() {
            parts.push(&msg.content);
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Builds a sanitized, bounded round snapshot from the finalized [`ChatRequest`] right before
/// it is sent to the provider (after folder setup, RAG injection, image fitting, and tool scoping).
fn capture_round_snapshot(chat_req: &ChatRequest, round_index: u32) -> RequestRoundSnapshot {
    let messages = chat_req
        .messages
        .iter()
        .map(|msg| RequestMessageSnapshot {
            role: msg.role,
            content: msg.content.clone(),
            reasoning: msg.reasoning.clone(),
            attachments: msg
                .attachments
                .iter()
                .map(|att| RequestAttachmentSnapshot {
                    name: att.name.clone(),
                    mime_type: att.mime_type.clone(),
                    kind: att.kind,
                    size_bytes: att.size_bytes,
                    data_included: att.has_image_data(),
                })
                .collect(),
            tool_calls: msg
                .tool_calls
                .iter()
                .map(|tc| RequestToolCallSnapshot {
                    server_id: tc.server_id.clone(),
                    tool_name: tc.tool_name.clone(),
                    arguments: tc.arguments.clone(),
                    output: tc.output.as_ref().map(|o| o.content.clone()),
                    is_error: tc.output.as_ref().is_some_and(|o| o.is_error),
                    image_count: tc.output.as_ref().map_or(0, |o| o.images().count()),
                    truncated: false,
                })
                .collect(),
            truncated: false,
        })
        .collect();

    let tools = chat_req
        .wire_tools()
        .map(|(wire_name, spec)| RequestToolSnapshot {
            wire_name,
            server_id: spec.server_id.clone(),
            name: spec.name.clone(),
            description: spec.description.clone(),
            input_schema: spec.input_schema.clone(),
            truncated: false,
        })
        .collect();

    RequestRoundSnapshot {
        round_index,
        messages,
        omitted_messages: 0,
        tools,
        omitted_tools: 0,
        replay_state_entries: u32::try_from(chat_req.replay_state.len()).unwrap_or(u32::MAX),
        truncated: false,
    }
}

/// Appends a round snapshot after scrubbing exact known credentials before bounding/truncation.
pub(super) fn append_round_snapshot(
    snapshot: &mut MessageRequestSnapshot,
    chat_req: &ChatRequest,
    round_index: u32,
    known_secrets: &[SecretKey],
) {
    snapshot
        .rounds
        .push(capture_round_snapshot(chat_req, round_index));
    snapshot.scrub_known_secrets(known_secrets.iter().map(SecretKey::expose));
    snapshot.sanitize_and_bound();
}

/// Constructs a sanitized, bounded [`MessageRequestSnapshot`] from round 0's finalized request.
pub(super) fn build_request_snapshot(
    provider: ProviderKind,
    chat_req: &ChatRequest,
    round_index: u32,
    known_secrets: &[SecretKey],
) -> MessageRequestSnapshot {
    let mut snapshot = MessageRequestSnapshot {
        provider,
        model: chat_req.model.clone(),
        params: chat_req.params.clone(),
        system_prompt: combined_system_prompt(chat_req),
        native_web_search: chat_req.native_web_search,
        supports_vision: chat_req.supports_vision,
        image_output: chat_req.image_output,
        discovered_max_output_tokens: chat_req.discovered_max_output_tokens,
        num_ctx: chat_req.num_ctx,
        tools_rejected: chat_req.tools_were_rejected(),
        captured_at: Utc::now(),
        rounds: vec![capture_round_snapshot(chat_req, round_index)],
        omitted_rounds: 0,
        truncated: false,
    };
    snapshot.scrub_known_secrets(known_secrets.iter().map(SecretKey::expose));
    snapshot.sanitize_and_bound();
    snapshot
}

/// Persists `snapshot` for `message_id` off the async executor without ever failing the LLM turn.
pub(super) async fn save_request_snapshot(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    mut snapshot: MessageRequestSnapshot,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let known_secrets = state.in_memory_snapshot_secrets();
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        snapshot.scrub_known_secrets(known_secrets.iter().map(SecretKey::expose));
        store.save_message_request_snapshot(message_id, conversation_id, &snapshot)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "could not persist message request snapshot"
            );
        }
        Err(err) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "message request snapshot persistence task failed"
            );
        }
    }
}

/// Loads an existing persisted snapshot (if any) so resumed turns append rounds instead of
/// overwriting earlier captured rounds.
pub(super) async fn load_existing_request_snapshot(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Option<MessageRequestSnapshot> {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.get_message_request_snapshot(conversation_id, message_id)
    })
    .await
    {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "could not load existing message request snapshot before resume"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "existing message request snapshot load task failed"
            );
            None
        }
    }
}

/// Loads the persisted request snapshot for `message_id` and sends it to `window_id` only.
pub(super) fn dispatch_load_message_request(
    state: &Arc<EngineState>,
    window_id: WindowId,
    request_seq: u64,
    conversation_id: ConversationId,
    message_id: MessageId,
) {
    let engine = Arc::clone(state);
    let store = Arc::clone(&state.store);
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            store.get_message_request_snapshot(conversation_id, message_id)
        })
        .await;
        let snapshot = match result {
            Ok(Ok(snap)) => snap.map(Box::new),
            Ok(Err(err)) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %err,
                    "could not load message request snapshot"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %err,
                    "message request snapshot load task failed"
                );
                None
            }
        };
        engine.emit(CoreEvent::MessageRequestLoaded {
            window_id,
            request_seq,
            conversation_id,
            message_id,
            snapshot,
        });
    });
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    use shale_core::{CoreError, CoreResult, McpServerConfig, ProviderConfig};
    use shale_store::MemorySecretStore;

    use super::*;
    use crate::engine::tests::test_engine_state_with_store;

    struct CountingFailingSecretStore {
        inner: MemorySecretStore,
        get_calls: AtomicUsize,
        failing_account: Option<String>,
        fail_enabled: AtomicBool,
        fail_has_enabled: AtomicBool,
    }

    impl CountingFailingSecretStore {
        fn new(failing_account: Option<String>) -> Self {
            Self {
                inner: MemorySecretStore::new(),
                get_calls: AtomicUsize::new(0),
                failing_account,
                fail_enabled: AtomicBool::new(false),
                fail_has_enabled: AtomicBool::new(false),
            }
        }

        fn get_calls(&self) -> usize {
            self.get_calls.load(Ordering::SeqCst)
        }

        fn reset_get_calls(&self) {
            self.get_calls.store(0, Ordering::SeqCst);
        }
    }

    impl SecretStore for CountingFailingSecretStore {
        fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_enabled.load(Ordering::SeqCst)
                && self.failing_account.as_deref() == Some(account)
            {
                return Err(CoreError::SecretStoreUnavailable(
                    "simulated keychain read failure".into(),
                ));
            }
            self.inner.get(account)
        }

        fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
            self.inner.set(account, secret)
        }

        fn delete(&self, account: &str) -> CoreResult<()> {
            self.inner.delete(account)
        }

        fn has(&self, account: &str) -> CoreResult<bool> {
            if self.fail_has_enabled.load(Ordering::SeqCst)
                && self.failing_account.as_deref() == Some(account)
            {
                return Err(CoreError::SecretStoreUnavailable(
                    "simulated keychain existence check failure".into(),
                ));
            }
            self.inner.has(account)
        }
    }

    #[tokio::test]
    async fn emit_providers_updated_never_calls_get_and_collect_hydrates_lazily_without_redundant_reads()
     {
        let secrets = Arc::new(CountingFailingSecretStore::new(None));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");
        let providers = store.list_provider_configs().expect("list providers");
        let openai = providers
            .iter()
            .find(|c| c.kind == ProviderKind::OpenAi)
            .expect("seeded openai")
            .clone();
        let anthropic = providers
            .iter()
            .find(|c| c.kind == ProviderKind::Anthropic)
            .expect("seeded anthropic")
            .clone();

        // Pre-seed OpenAI key before startup (simulating restart).
        let pre_existing_key = "preexisting_opaque_openai_112233";
        secrets
            .set(&openai.keychain_account, &SecretKey::new(pre_existing_key))
            .expect("seed openai key");
        secrets.reset_get_calls();

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // Startup provider status check must NEVER call secrets.get(), while still capturing
        // env-resolved keys purely in-process.
        let env_anthropic_key = "env_opaque_anthropic_445566";
        state
            .emit_providers_updated_with_env_lookup(move |var| {
                (var == "ANTHROPIC_API_KEY").then(|| env_anthropic_key.to_owned())
            })
            .await;

        assert_eq!(
            secrets.get_calls(),
            0,
            "emit_providers_updated must never call secrets.get()"
        );
        let in_mem = state.in_memory_snapshot_secrets();
        assert!(
            in_mem.iter().any(|k| k.expose() == env_anthropic_key),
            "in-process env key must be captured during emit_providers_updated"
        );

        // First snapshot capture lazily hydrates OpenAI from keychain (exactly 1 get) while
        // preserving the env-resolved Anthropic key captured above.
        let collected = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            1,
            "first collect_snapshot_secrets() must call secrets.get() exactly once for the unremembered keychain account"
        );
        let exposed: Vec<&str> = collected.iter().map(SecretKey::expose).collect();
        assert!(exposed.contains(&pre_existing_key), "{exposed:?}");
        assert!(exposed.contains(&env_anthropic_key), "{exposed:?}");

        // Second status scan and second snapshot capture incur zero extra secrets.get() calls.
        secrets.reset_get_calls();
        state
            .emit_providers_updated_with_env_lookup(move |var| {
                (var == "ANTHROPIC_API_KEY").then(|| env_anthropic_key.to_owned())
            })
            .await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "emit_providers_updated must incur zero secrets.get() calls"
        );
        let collected_second = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "already-hydrated provider accounts must incur zero extra secrets.get() calls"
        );
        assert!(
            collected_second
                .iter()
                .any(|k| k.expose() == pre_existing_key)
        );
        assert!(
            collected_second
                .iter()
                .any(|k| k.expose() == env_anthropic_key)
        );

        // SaveApiKey pattern: remembering before emit_providers_updated incurs zero extra get()
        // calls across both emit_providers_updated and collect_snapshot_secrets.
        let saved_key = "saved_opaque_anthropic_778899";
        secrets
            .set(&anthropic.keychain_account, &SecretKey::new(saved_key))
            .expect("set anthropic");
        state.remember_provider_secret(
            anthropic.keychain_account.clone(),
            SecretKey::new(saved_key),
        );
        state.invalidate_provider_cache();
        secrets.reset_get_calls();
        state.emit_providers_updated_with_env_lookup(|_| None).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "SaveApiKey-remembered account must incur zero secrets.get() calls in emit_providers_updated"
        );

        let collected_after_invalidation = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "SaveApiKey-remembered account must incur zero extra secrets.get() calls in collect_snapshot_secrets"
        );
        let exposed_after: Vec<&str> = collected_after_invalidation
            .iter()
            .map(SecretKey::expose)
            .collect();
        assert!(
            exposed_after.contains(&pre_existing_key),
            "{exposed_after:?}"
        );
        assert!(exposed_after.contains(&saved_key), "{exposed_after:?}");
        assert!(
            !exposed_after.contains(&env_anthropic_key),
            "unset env var must be pruned on refresh"
        );

        // Adding a new provider config whose keychain account already holds a secret marks
        // hydration dirty during emit_providers_updated (0 get calls) and hydrates only that
        // new account on the next collect_snapshot_secrets (1 get call).
        let mut custom = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        custom.base_url = "http://127.0.0.1:2/v1".into();
        custom.enabled = true;
        let custom_key = "preexisting_opaque_custom_554433";
        state
            .store
            .upsert_provider_config(&custom)
            .expect("upsert custom provider");
        secrets
            .set(&custom.keychain_account, &SecretKey::new(custom_key))
            .expect("set custom key");
        secrets.reset_get_calls();
        state.emit_providers_updated_with_env_lookup(|_| None).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "discovering a newly present keychain account must not call secrets.get() in emit_providers_updated"
        );
        let after_custom = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            1,
            "lazy re-hydration must only call secrets.get() for the unremembered custom account"
        );
        assert!(after_custom.iter().any(|k| k.expose() == custom_key));
        assert!(after_custom.iter().any(|k| k.expose() == pre_existing_key));

        // Removing a key forgets it and prunes it cleanly with zero get() calls.
        secrets.reset_get_calls();
        secrets
            .delete(&anthropic.keychain_account)
            .expect("delete anthropic");
        state.forget_provider_secret(&anthropic.keychain_account);
        state.invalidate_provider_cache();
        state.emit_providers_updated_with_env_lookup(|_| None).await;
        let after_delete = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 0);
        assert!(
            !after_delete.iter().any(|k| k.expose() == saved_key),
            "deleted provider key must be removed from known snapshot secrets"
        );
    }

    #[tokio::test]
    async fn resolve_provider_client_retains_secret_across_cache_invalidation() {
        let secrets = Arc::new(CountingFailingSecretStore::new(None));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");
        let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        cfg.base_url = "http://127.0.0.1:1/v1".into();
        cfg.enabled = true;
        store.upsert_provider_config(&cfg).expect("upsert cfg");
        let resolved_key = "resolved_opaque_provider_key_9988";
        secrets
            .set(&cfg.keychain_account, &SecretKey::new(resolved_key))
            .expect("set key");

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // Resolve client WITHOUT having called emit_providers_updated first.
        let _ = state
            .resolve_provider_client(Some(cfg.id), ProviderKind::OpenAiCompatible, false)
            .await
            .expect("resolve client");

        // Invalidate provider cache (clearing `provider_cache.entries`) — known secrets must remain.
        state.invalidate_provider_cache();
        assert!(state.cached_provider_secrets().is_empty());

        // `resolve_provider_client` already remembered `cfg.keychain_account`, and no other
        // provider has a saved key, so lazy hydration incurs zero extra `secrets.get()` calls.
        secrets.reset_get_calls();
        let snapshot_secrets = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "already-resolved provider account must not be re-read during lazy hydration"
        );
        assert!(
            snapshot_secrets.iter().any(|k| k.expose() == resolved_key),
            "resolved provider secret must survive invalidate_provider_cache()"
        );
    }

    #[tokio::test]
    async fn collect_snapshot_secrets_retries_provider_hydration_after_get_and_has_errors() {
        let temp_store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("store");
        let anthropic_account = temp_store
            .list_provider_configs()
            .expect("list")
            .into_iter()
            .find(|c| c.kind == ProviderKind::Anthropic)
            .expect("anthropic")
            .keychain_account;
        drop(temp_store);

        let secrets = Arc::new(CountingFailingSecretStore::new(Some(
            anthropic_account.clone(),
        )));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");
        let openai_account = store
            .list_provider_configs()
            .expect("list")
            .into_iter()
            .find(|c| c.kind == ProviderKind::OpenAi)
            .expect("openai")
            .keychain_account;

        let openai_key = "healthy_openai_opaque_101010";
        let anthropic_key = "flaky_anthropic_opaque_202020";
        secrets
            .set(&openai_account, &SecretKey::new(openai_key))
            .expect("seed openai");
        secrets
            .set(&anthropic_account, &SecretKey::new(anthropic_key))
            .expect("seed anthropic");

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // Fail `secrets.get()` on Anthropic: OpenAI must still be hydrated and returned,
        // while `providers_hydrated` stays false for retry.
        secrets.fail_enabled.store(true, Ordering::SeqCst);
        secrets.reset_get_calls();
        let partial = collect_snapshot_secrets(&state).await;
        assert!(
            partial.iter().any(|k| k.expose() == openai_key),
            "healthy provider secret must still be collected when another provider fails get()"
        );
        assert!(
            !state
                .known_snapshot_secrets
                .lock()
                .expect("lock")
                .providers_hydrated,
            "providers_hydrated must remain false after a keychain get() error"
        );

        // Once the error clears, next capture retries ONLY Anthropic (1 get call, skipping
        // already-remembered OpenAI) and then marks providers_hydrated = true.
        secrets.fail_enabled.store(false, Ordering::SeqCst);
        secrets.reset_get_calls();
        let full = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            1,
            "retry must skip already-remembered healthy account and only read the failing account"
        );
        assert!(full.iter().any(|k| k.expose() == openai_key));
        assert!(full.iter().any(|k| k.expose() == anthropic_key));
        assert!(
            state
                .known_snapshot_secrets
                .lock()
                .expect("lock")
                .providers_hydrated
        );

        // Subsequent capture incurs zero get() calls.
        secrets.reset_get_calls();
        let cached = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 0);
        assert!(cached.iter().any(|k| k.expose() == openai_key));
        assert!(cached.iter().any(|k| k.expose() == anthropic_key));

        // Clear all remembered provider secrets and simulate a `has()` failure on Anthropic.
        state.clear_remembered_provider_secrets();
        secrets.fail_has_enabled.store(true, Ordering::SeqCst);
        secrets.reset_get_calls();
        let partial_has = collect_snapshot_secrets(&state).await;
        assert!(
            partial_has.iter().any(|k| k.expose() == openai_key),
            "healthy provider must still hydrate when another provider fails has()"
        );
        assert!(
            !state
                .known_snapshot_secrets
                .lock()
                .expect("lock")
                .providers_hydrated,
            "providers_hydrated must remain false after a keychain has() error"
        );

        secrets.fail_has_enabled.store(false, Ordering::SeqCst);
        secrets.reset_get_calls();
        let recovered = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 1);
        assert!(recovered.iter().any(|k| k.expose() == openai_key));
        assert!(recovered.iter().any(|k| k.expose() == anthropic_key));
    }

    #[tokio::test]
    async fn provider_hydration_reconcile_respects_clear_rotation_deletion_and_dirty_guards() {
        let secrets = Arc::new(CountingFailingSecretStore::new(None));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");
        let providers = store.list_provider_configs().expect("list providers");
        let openai = providers
            .iter()
            .find(|c| c.kind == ProviderKind::OpenAi)
            .expect("openai")
            .keychain_account
            .clone();
        let anthropic = providers
            .iter()
            .find(|c| c.kind == ProviderKind::Anthropic)
            .expect("anthropic")
            .keychain_account
            .clone();

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // 1. Concurrent rotation + deletion must not be clobbered by a stale hydration snapshot.
        let snap_before_mutation = state.provider_secret_hydration_snapshot();
        state.remember_provider_secret(openai.clone(), SecretKey::new("rotated_new_openai_key"));
        state.forget_provider_secret(&anthropic);
        {
            let mut known = state.known_snapshot_secrets.lock().expect("lock");
            reconcile_hydrated_provider_secrets(
                &mut known,
                &snap_before_mutation,
                HydratedProviderSecrets {
                    keychain: vec![
                        (openai.clone(), SecretKey::new("stale_old_openai_key")),
                        (anthropic.clone(), SecretKey::new("deleted_anthropic_key")),
                    ],
                    env_secrets: None,
                    had_errors: false,
                },
            );
            assert_eq!(
                known.providers.get(&openai).map(SecretKey::expose),
                Some("rotated_new_openai_key"),
                "stale hydration must not overwrite a rotated secret"
            );
            assert!(
                !known.providers.contains_key(&anthropic),
                "stale hydration must not resurrect a deleted secret"
            );
        }

        // 2. Concurrent `clear_remembered_provider_secrets()` must reject stale hydrated values
        //    and keep `providers_hydrated = false` so the next capture re-hydrates fresh secrets.
        state.invalidate_provider_snapshot_hydration();
        let snap_before_clear = state.provider_secret_hydration_snapshot();
        secrets
            .set(&openai, &SecretKey::new("upgraded_keychain_openai_key"))
            .expect("seed upgraded openai");
        state.clear_remembered_provider_secrets();
        {
            let mut known = state.known_snapshot_secrets.lock().expect("lock");
            reconcile_hydrated_provider_secrets(
                &mut known,
                &snap_before_clear,
                HydratedProviderSecrets {
                    keychain: vec![(openai.clone(), SecretKey::new("pre_clear_stale_key"))],
                    env_secrets: None,
                    had_errors: false,
                },
            );
            assert!(
                known.providers.is_empty(),
                "stale pre-clear hydration must not repopulate providers after clear"
            );
            assert!(
                !known.providers_hydrated,
                "stale pre-clear hydration must not set providers_hydrated = true"
            );
        }
        secrets.reset_get_calls();
        let rehydrated = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 1);
        assert!(
            rehydrated
                .iter()
                .any(|k| k.expose() == "upgraded_keychain_openai_key")
        );

        // 3. Concurrent dirty invalidation (e.g. emit_providers_updated observing a newly present
        //    unremembered keychain account) prevents an older hydration snapshot from marking
        //    `providers_hydrated = true`.
        state.invalidate_provider_snapshot_hydration();
        let stale_hydration_snap = state.provider_secret_hydration_snapshot();
        secrets
            .set(
                &anthropic,
                &SecretKey::new("newly_discovered_anthropic_key"),
            )
            .expect("seed anthropic");
        state.emit_providers_updated_with_env_lookup(|_| None).await;
        {
            let mut known = state.known_snapshot_secrets.lock().expect("lock");
            reconcile_hydrated_provider_secrets(
                &mut known,
                &stale_hydration_snap,
                HydratedProviderSecrets {
                    keychain: Vec::new(),
                    env_secrets: None,
                    had_errors: false,
                },
            );
            assert!(
                !known.providers_hydrated,
                "hydration snapshot predating dirty invalidation must not mark providers_hydrated = true"
            );
        }
        secrets.reset_get_calls();
        let after_dirty = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 1);
        assert!(
            after_dirty
                .iter()
                .any(|k| k.expose() == "newly_discovered_anthropic_key")
        );
    }

    #[tokio::test]
    async fn collect_snapshot_secrets_lazily_captures_env_vars_before_emit_providers_updated() {
        let secrets = Arc::new(CountingFailingSecretStore::new(None));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");
        let openai = store
            .list_provider_configs()
            .expect("list")
            .into_iter()
            .find(|c| c.kind == ProviderKind::OpenAi)
            .expect("openai");

        let keychain_openai = "lazy_only_openai_opaque_334455";
        let env_anthropic = "lazy_only_anthropic_env_667788";
        secrets
            .set(&openai.keychain_account, &SecretKey::new(keychain_openai))
            .expect("seed openai");
        secrets.reset_get_calls();

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // Call collect_snapshot_secrets WITHOUT running emit_providers_updated first.
        let collected = collect_snapshot_secrets_with_env_lookup(&state, move |var| {
            (var == "ANTHROPIC_API_KEY").then(|| env_anthropic.to_owned())
        })
        .await;
        assert_eq!(secrets.get_calls(), 1);
        assert!(collected.iter().any(|k| k.expose() == keychain_openai));
        assert!(collected.iter().any(|k| k.expose() == env_anthropic));

        // Second call hits cache with zero keychain reads and preserves both secrets.
        secrets.reset_get_calls();
        let cached = collect_snapshot_secrets(&state).await;
        assert_eq!(secrets.get_calls(), 0);
        assert!(cached.iter().any(|k| k.expose() == keychain_openai));
        assert!(cached.iter().any(|k| k.expose() == env_anthropic));
    }

    #[tokio::test]
    async fn collect_snapshot_secrets_survives_partial_mcp_failure_and_caches_when_healthy() {
        let failing_acct = shale_store::repo::mcp_env_account("mcp-broken", "BROKEN_TOK");
        let secrets = Arc::new(CountingFailingSecretStore::new(Some(failing_acct)));
        let store = Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
            .expect("open store");

        let broken_secret = "mcp_broken_opaque_111111";
        let healthy_secret = "mcp_healthy_opaque_222222";
        let mut env_broken = BTreeMap::new();
        env_broken.insert("BROKEN_TOK".into(), broken_secret.into());
        store
            .upsert_mcp_server(&McpServerConfig {
                id: "mcp-broken".into(),
                name: "Broken MCP".into(),
                transport: McpTransport::Stdio {
                    command: "echo".into(),
                    args: Vec::new(),
                    env: env_broken,
                },
                enabled: false,
                tool_timeout_secs: None,
            })
            .expect("upsert broken");

        let mut env_healthy = BTreeMap::new();
        env_healthy.insert("HEALTHY_TOK".into(), healthy_secret.into());
        store
            .upsert_mcp_server(&McpServerConfig {
                id: "mcp-healthy".into(),
                name: "Healthy MCP".into(),
                transport: McpTransport::Stdio {
                    command: "echo".into(),
                    args: Vec::new(),
                    env: env_healthy,
                },
                enabled: false,
                tool_timeout_secs: None,
            })
            .expect("upsert healthy");

        let (state, _rx) =
            test_engine_state_with_store(store, Arc::clone(&secrets) as Arc<dyn SecretStore>);

        // Simulate failure on mcp-broken: mcp-healthy must STILL be collected and scrubbed!
        secrets.fail_enabled.store(true, Ordering::SeqCst);
        let partial = collect_snapshot_secrets(&state).await;
        assert!(
            partial.iter().any(|k| k.expose() == healthy_secret),
            "single failing MCP server must not abort secret scrubbing for remaining servers"
        );

        // Once the keychain error clears, the next collection reads both secrets and caches them.
        secrets.fail_enabled.store(false, Ordering::SeqCst);
        secrets.reset_get_calls();
        let full_first = collect_snapshot_secrets(&state).await;
        let first_gets = secrets.get_calls();
        assert!(
            first_gets >= 2,
            "expected initial MCP secret reads, got {first_gets}"
        );
        assert!(full_first.iter().any(|k| k.expose() == broken_secret));
        assert!(full_first.iter().any(|k| k.expose() == healthy_secret));

        // Subsequent round reuses cached MCP secrets with zero extra keychain reads.
        secrets.reset_get_calls();
        let full_second = collect_snapshot_secrets(&state).await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "cached MCP secrets must not re-read keychain on subsequent rounds"
        );
        assert!(full_second.iter().any(|k| k.expose() == broken_secret));
        assert!(full_second.iter().any(|k| k.expose() == healthy_secret));

        // Invalidation triggers a fresh read on the next collection.
        state.invalidate_mcp_snapshot_secrets();
        secrets.reset_get_calls();
        let _ = collect_snapshot_secrets(&state).await;
        assert!(
            secrets.get_calls() >= 2,
            "invalidated MCP cache must re-hydrate on next snapshot capture"
        );
    }
}
