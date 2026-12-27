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
    RequestToolCallSnapshot, RequestToolSnapshot, Role, SecretKey, WindowId,
};
use shale_providers::ChatRequest;
use shale_store::Store;
use tokio::sync::Mutex as AsyncMutex;

use super::EngineState;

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
    /// Per-account revision bumped on explicit provider secret updates (`remember`/`forget`).
    provider_account_revisions: HashMap<String, u64>,
    /// Active provider secrets from `SecretStore`, keyed by `keychain_account`.
    providers: HashMap<String, SecretKey>,
    /// Active provider secrets resolved from environment variables.
    provider_env: HashMap<String, SecretKey>,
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
    account_revisions: HashMap<String, u64>,
    pub(super) remembered_accounts: HashSet<String>,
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
        known.providers.clear();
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
            account_revisions: known.provider_account_revisions.clone(),
            remembered_accounts: known.providers.keys().cloned().collect(),
        }
    }

    pub(super) fn reconcile_provider_snapshot_secrets(
        &self,
        snapshot: &ProviderSecretHydrationSnapshot,
        hydrated: Vec<(String, SecretKey)>,
        keep_keychain_accounts: &HashSet<String>,
        env_secrets: HashMap<String, SecretKey>,
    ) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let KnownSnapshotSecrets {
            provider_clear_generation,
            provider_account_revisions,
            providers,
            provider_env,
            ..
        } = &mut *known;
        *provider_env = env_secrets
            .into_iter()
            .filter(|(_, key)| !key.is_empty())
            .collect();
        if *provider_clear_generation != snapshot.clear_generation {
            return;
        }
        for (account, secret) in hydrated {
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
                providers.insert(account, secret);
            }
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

/// Collects active provider, web-search, and MCP/OAuth secrets for exact-value snapshot scrubbing.
pub(super) async fn collect_snapshot_secrets(state: &Arc<EngineState>) -> Vec<SecretKey> {
    let mut secrets = state.cached_provider_secrets();
    let cached_mcp = {
        let known = state
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        secrets.extend(known.providers.values().cloned());
        secrets.extend(known.provider_env.values().cloned());
        secrets.extend(known.web_search.values().cloned());
        match &known.mcp_secrets {
            Some(mcp) => Ok(mcp.clone()),
            None => Err(known.mcp_generation),
        }
    };
    match cached_mcp {
        Ok(mcp_secrets) => secrets.extend(mcp_secrets),
        Err(mcp_gen) => {
            let store = Arc::clone(&state.store);
            match tokio::task::spawn_blocking(move || collect_mcp_secrets(&store)).await {
                Ok((mcp_secrets, had_errors)) => {
                    if !had_errors {
                        let mut known = state
                            .known_snapshot_secrets
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if known.mcp_generation == mcp_gen {
                            known.mcp_secrets = Some(mcp_secrets.clone());
                        }
                    }
                    secrets.extend(mcp_secrets);
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "MCP secret collection task failed during snapshot capture"
                    );
                }
            }
        }
    }
    secrets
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

    use shale_core::{CoreError, CoreResult, McpServerConfig, ProviderConfig, SecretStore};
    use shale_store::MemorySecretStore;

    use super::*;
    use crate::engine::tests::test_engine_state_with_store;

    struct CountingFailingSecretStore {
        inner: MemorySecretStore,
        get_calls: AtomicUsize,
        failing_account: Option<String>,
        fail_enabled: AtomicBool,
    }

    impl CountingFailingSecretStore {
        fn new(failing_account: Option<String>) -> Self {
            Self {
                inner: MemorySecretStore::new(),
                get_calls: AtomicUsize::new(0),
                failing_account,
                fail_enabled: AtomicBool::new(false),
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
            self.inner.has(account)
        }
    }

    #[tokio::test]
    async fn emit_providers_updated_hydrates_preexisting_keychain_and_env_keys_without_redundant_reads()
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

        // First scan hydrates OpenAI from keychain (1 get) and captures env-resolved Anthropic key (0 gets).
        let env_anthropic_key = "env_opaque_anthropic_445566";
        state
            .emit_providers_updated_with_env_lookup(move |var| {
                (var == "ANTHROPIC_API_KEY").then(|| env_anthropic_key.to_owned())
            })
            .await;

        assert_eq!(
            secrets.get_calls(),
            1,
            "must call secrets.get() exactly once for the unremembered keychain account"
        );

        let collected = collect_snapshot_secrets(&state).await;
        let exposed: Vec<&str> = collected.iter().map(SecretKey::expose).collect();
        assert!(exposed.contains(&pre_existing_key), "{exposed:?}");
        assert!(exposed.contains(&env_anthropic_key), "{exposed:?}");

        // Second scan sees OpenAI is already remembered -> zero extra secrets.get() calls.
        secrets.reset_get_calls();
        state
            .emit_providers_updated_with_env_lookup(move |var| {
                (var == "ANTHROPIC_API_KEY").then(|| env_anthropic_key.to_owned())
            })
            .await;
        assert_eq!(
            secrets.get_calls(),
            0,
            "already-remembered provider accounts must incur zero extra secrets.get() calls"
        );

        // SaveApiKey pattern: remembering before emit_providers_updated incurs zero extra get() calls.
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
            "SaveApiKey-remembered account must incur zero extra secrets.get() calls in emit_providers_updated"
        );

        let collected_after_invalidation = collect_snapshot_secrets(&state).await;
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

        // Removing a key forgets it and prunes it cleanly.
        secrets
            .delete(&anthropic.keychain_account)
            .expect("delete anthropic");
        state.forget_provider_secret(&anthropic.keychain_account);
        state.invalidate_provider_cache();
        state.emit_providers_updated_with_env_lookup(|_| None).await;
        let after_delete = collect_snapshot_secrets(&state).await;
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

        let snapshot_secrets = collect_snapshot_secrets(&state).await;
        assert!(
            snapshot_secrets.iter().any(|k| k.expose() == resolved_key),
            "resolved provider secret must survive invalidate_provider_cache()"
        );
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
