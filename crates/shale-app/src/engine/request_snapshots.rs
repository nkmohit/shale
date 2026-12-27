//! Capturing, sanitizing, persisting, and loading per-message provider request snapshots.

use std::collections::{BTreeSet, HashMap};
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

/// In-memory index of active provider and web-search secrets observed during this session
/// so snapshot scrubbing never triggers extra OS keychain reads on every turn.
#[derive(Default)]
pub(super) struct KnownSnapshotSecrets {
    providers: HashMap<String, SecretKey>,
    web_search: HashMap<String, SecretKey>,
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
        known.providers.insert(account, secret);
    }

    pub(super) fn forget_provider_secret(&self, account: &str) {
        let mut known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        known.providers.remove(account);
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

    pub(super) fn in_memory_snapshot_secrets(&self) -> Vec<SecretKey> {
        let mut secrets = self.cached_provider_secrets();
        let known = self
            .known_snapshot_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        secrets.extend(known.providers.values().cloned());
        secrets.extend(known.web_search.values().cloned());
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

fn collect_mcp_secrets(store: &Store) -> Vec<SecretKey> {
    let servers = match store.list_mcp_servers() {
        Ok(servers) => servers,
        Err(err) => {
            tracing::warn!(error = %err, "could not list MCP servers for request snapshot scrubbing");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    let secrets = store.secrets();
    for server in servers {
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
        if let Ok(index) = store.load_mcp_oauth_index(&server.id) {
            let mut issuers: BTreeSet<String> = index.issuers.into_iter().collect();
            if let Some(active) = index.active_issuer {
                issuers.insert(active);
            }
            for issuer in issuers {
                let token_account = format!("mcp:{}:oauth:tokens:{issuer}", server.id);
                if let Ok(Some(raw)) = secrets.get(&token_account) {
                    push_oauth_json_secrets(&mut out, raw.expose(), true);
                }
                let client_account = format!("mcp:{}:oauth:client:{issuer}", server.id);
                if let Ok(Some(raw)) = secrets.get(&client_account) {
                    push_oauth_json_secrets(&mut out, raw.expose(), false);
                }
            }
        }
    }
    out
}

/// Collects active provider, web-search, and MCP/OAuth secrets for exact-value snapshot scrubbing.
pub(super) async fn collect_snapshot_secrets(state: &Arc<EngineState>) -> Vec<SecretKey> {
    let mut secrets = state.in_memory_snapshot_secrets();
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || collect_mcp_secrets(&store)).await {
        Ok(mcp_secrets) => secrets.extend(mcp_secrets),
        Err(err) => {
            tracing::warn!(error = %err, "MCP secret collection task failed during snapshot capture");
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
