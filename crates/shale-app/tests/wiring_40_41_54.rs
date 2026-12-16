//! End-to-end integration tests for backend wiring (#40, #41) and MCP secret/approval
//! isolation (#54, #55).
//!
//! Every test runs 100% locally against ephemeral loopback HTTP servers (`127.0.0.1:0`),
//! temporary directories, and `MemorySecretStore` — zero real internet requests.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, AssistantPreset, ConversationId, CoreEvent, ExportFormat,
    McpServerConfig, McpServerStatus, McpTransport, MessageStatus, ModelParams, NotificationLevel,
    PresetId, ProviderConfig, ProviderId, ProviderKind, SecretKey, SecretStore, SendMode,
    UpdateCheckStatus,
};
use shale_providers::{LocalProbeKind, LocalRuntimeTarget, current_platform_target, sha256_hex};
use shale_store::{MemorySecretStore, Store};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

async fn wait_bootstrap(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) -> AppPreferences {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut prefs: Option<AppPreferences> = None;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && prefs.is_some()) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::PreferencesLoaded { preferences } => prefs = Some(preferences),
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");

    prefs.expect("bootstrap must emit PreferencesLoaded")
}

fn base_test_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

/// Reads one full HTTP/1.1 request (headers + Content-Length body) from a loopback socket.
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, String) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = socket.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            return (String::new(), String::new(), String::new());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = header_text
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = socket.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let req_line = header_text.lines().next().unwrap_or("").to_owned();
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    (req_line, header_text, body)
}

#[derive(Default)]
struct CapturedHttpRequest {
    auth_header: Option<String>,
    body: String,
}

/// Spawns a tiny OpenAI-compatible loopback mock server serving `/v1/models` and
/// `/v1/chat/completions`, recording every received Authorization header and JSON body.
async fn spawn_capturing_openai_mock(
    model_id: &'static str,
    reply_text: &'static str,
) -> (
    String,
    Arc<Mutex<Vec<CapturedHttpRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");
    let captured = Arc::new(Mutex::new(Vec::<CapturedHttpRequest>::new()));
    let cap_clone = Arc::clone(&captured);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_clone);
            tokio::spawn(async move {
                let (req_line, headers, body) = read_http_request(&mut socket).await;
                let auth_header = headers.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_owned())
                });
                if let Ok(mut list) = cap.lock() {
                    list.push(CapturedHttpRequest {
                        auth_header,
                        body: body.clone(),
                    });
                }

                if req_line.starts_with("GET ") && req_line.contains("/models") {
                    let payload = serde_json::json!({
                        "object": "list",
                        "data": [
                            { "id": model_id, "object": "model", "owned_by": "vllm" }
                        ]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    return;
                }

                let chunk = serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": { "content": reply_text },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let done_chunk = serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 5 }
                });
                let sse = format!("data: {chunk}\n\ndata: {done_chunk}\n\ndata: [DONE]\n\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, captured, task)
}

#[tokio::test]
async fn multi_instance_provider_routing_presets_and_delete() {
    let (url_a, cap_a, task_a) = spawn_capturing_openai_mock("alpha-1", "reply-from-alpha").await;
    let (url_b, cap_b, task_b) = spawn_capturing_openai_mock("beta-2", "reply-from-beta").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // 1. Install two built-in OpenAI-compatible presets (Groq & DeepSeek) and verify both coexist.
    handle
        .send(AppCommand::InstallProviderPreset {
            preset_id: "groq".into(),
        })
        .unwrap();
    let groq_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.keychain_account == "provider:groq")
            .map(|p| p.id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::InstallProviderPreset {
            preset_id: "deepseek".into(),
        })
        .unwrap();
    let deepseek_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => {
            let has_groq = providers.iter().any(|p| p.id == groq_id);
            let ds = providers
                .iter()
                .find(|p| p.keychain_account == "provider:deepseek")
                .map(|p| p.id);
            if has_groq { ds } else { None }
        }
        _ => None,
    })
    .await;
    assert_ne!(groq_id, deepseek_id);

    // 2. Save two custom OpenAiCompatible providers pointing at distinct loopback servers.
    let id_a = ProviderId::new();
    let id_b = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: id_a,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Custom Alpha".into(),
                base_url: url_a.clone(),
                enabled: true,
                keychain_account: "provider:custom-alpha".into(),
            },
        })
        .unwrap();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: id_b,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Custom Beta".into(),
                base_url: url_b.clone(),
                enabled: true,
                keychain_account: "provider:custom-beta".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == id_a) && providers.iter().any(|p| p.id == id_b) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // 3. Store distinct API keys by provider_id (empty account resolves from ProviderConfig).
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
            account: String::new(),
            api_key: SecretKey::new("sk-alpha-secret-111"),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
            account: String::new(),
            api_key: SecretKey::new("sk-beta-secret-222"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_provider_ids,
            ..
        } if configured_provider_ids.contains(&id_a) && configured_provider_ids.contains(&id_b) => {
            Some(())
        }
        _ => None,
    })
    .await;

    // 4. RefreshModels by provider_id hits the respective server and tags ModelsUpdated with provider_id.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    let models_a = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id,
            models,
            ..
        } if provider_id == Some(id_a) => Some(models),
        _ => None,
    })
    .await;
    assert!(models_a.iter().any(|m| m.id == "alpha-1"));

    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
        })
        .unwrap();
    let models_b = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id,
            models,
            ..
        } if provider_id == Some(id_b) => Some(models),
        _ => None,
    })
    .await;
    assert!(models_b.iter().any(|m| m.id == "beta-2"));

    // 5. Send messages routed explicitly to id_a and id_b and verify separate endpoints + Bearer keys.
    let conv_a = ConversationId::new();
    let conv_b = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Hello Alpha".into(),
            attachments: vec![],
            provider_id: Some(id_a),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "alpha-1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let mut text_a = String::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_a => {
            text_a.push_str(&text_delta);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_a => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on A: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(text_a, "reply-from-alpha");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_b,
            parent_id: None,
            content: "Hello Beta".into(),
            attachments: vec![],
            provider_id: Some(id_b),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "beta-2".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    let mut text_b = String::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_b => {
            text_b.push_str(&text_delta);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_b => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on B: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(text_b, "reply-from-beta");

    assert!(
        cap_a
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.auth_header.as_deref() == Some("Bearer sk-alpha-secret-111"))
    );
    assert!(
        cap_b
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.auth_header.as_deref() == Some("Bearer sk-beta-secret-222"))
    );

    // 6. DeleteProviderConfig removes id_a without touching id_b.
    handle
        .send(AppCommand::DeleteProviderConfig { provider_id: id_a })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if !providers.iter().any(|p| p.id == id_a)
                && providers.iter().any(|p| p.id == id_b) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
    task_a.abort();
    task_b.abort();
}

#[tokio::test]
async fn local_knowledge_rag_indexes_injects_cited_context_and_respects_toggles() {
    let kb_dir = tempdir().unwrap();
    std::fs::write(
        kb_dir.path().join("architecture.md"),
        "# Warp Engine\n\nThe ZirconiumWarpEngine processes 42-byte ring frames with zero heap allocation.\n",
    )
    .unwrap();

    let (mock_url, captured, mock_task) =
        spawn_capturing_openai_mock("rag-model", "Ring frames are 42 bytes [1].").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = mock_url;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    // 1. Add and index local knowledge folder.
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: kb_dir.path().to_string_lossy().into_owned(),
        })
        .unwrap();
    let (folder_id, files_indexed, chunks_indexed) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::KnowledgeFolderIndexed {
                folder_id,
                files_indexed,
                chunks_indexed,
                ..
            } => Some((folder_id, files_indexed, chunks_indexed)),
            _ => None,
        })
        .await;
    assert_eq!(files_indexed, 1);
    assert!(chunks_indexed >= 1);

    let folders = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders }
            if folders
                .iter()
                .any(|f| f.id == folder_id && f.doc_count == 1) =>
        {
            Some(folders)
        }
        _ => None,
    })
    .await;
    assert_eq!(folders.len(), 1);

    // 2. Send a RAG-enabled message and verify citations event + injected system context.
    let conv_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "How large are ZirconiumWarpEngine ring frames?".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams {
                system_prompt: Some("You are concise.".into()),
                ..ModelParams::default()
            },
            use_knowledge: true,
        })
        .unwrap();

    let mut got_citations = Vec::new();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded {
            conversation_id,
            citations,
            ..
        } if conversation_id == conv_id => {
            got_citations = citations;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;

    assert!(
        !got_citations.is_empty(),
        "expected KnowledgeCitationsLoaded with retrieved passages"
    );
    assert_eq!(got_citations[0].relative_path, "architecture.md");
    assert!(got_citations[0].excerpt.contains("42-byte ring frames"));

    let last_body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(
        last_body.contains("You are concise.")
            && last_body.contains("<retrieved_document")
            && last_body.contains("42-byte ring frames"),
        "expected hardened retrieved_document citations in system prompt, got: {last_body}"
    );

    // 3. Toggle folder OFF -> next RAG query retrieves zero passages.
    handle
        .send(AppCommand::ToggleKnowledgeFolder {
            folder_id: folder_id.clone(),
            enabled: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders }
            if folders.iter().any(|f| f.id == folder_id && !f.enabled) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_off = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_off,
            parent_id: None,
            content: "How large are ZirconiumWarpEngine ring frames?".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "rag-model".into(),
            params: ModelParams::default(),
            use_knowledge: true,
        })
        .unwrap();
    let mut saw_citations_when_disabled = false;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeCitationsLoaded {
            conversation_id, ..
        } if conversation_id == conv_off => {
            saw_citations_when_disabled = true;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_off => Some(()),
        _ => None,
    })
    .await;
    assert!(!saw_citations_when_disabled);
    let disabled_body = captured.lock().unwrap().last().unwrap().body.clone();
    assert!(!disabled_body.contains("<retrieved_document"));

    // 4. Reindex and remove folder.
    std::fs::write(
        kb_dir.path().join("notes.md"),
        "Second indexed knowledge file for reindex check.\n",
    )
    .unwrap();
    handle
        .send(AppCommand::ReindexKnowledgeFolder {
            folder_id: folder_id.clone(),
        })
        .unwrap();
    let new_files = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            folder_id: fid,
            files_indexed,
            ..
        } if fid == folder_id => Some(files_indexed),
        _ => None,
    })
    .await;
    assert_eq!(new_files, 1);

    handle
        .send(AppCommand::RemoveKnowledgeFolder {
            folder_id: folder_id.clone(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } if folders.is_empty() => Some(()),
        _ => None,
    })
    .await;

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn manual_update_checker_never_pings_on_startup_and_verifies_loopback_release() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let target = current_platform_target();
    let asset_name = format!("shale-v9.9.9-{target}.tar.gz");
    let expected_digest = sha256_hex(b"synthetic-release-archive");
    let release_endpoint = format!("http://{addr}/releases/latest");
    let asset_url = format!("http://{addr}/assets/{asset_name}");
    let sums_url = format!("http://{addr}/assets/SHA256SUMS.txt");
    let html_url = format!("http://{addr}/releases/tag/v9.9.9");

    let release_json = serde_json::json!({
        "tag_name": "v9.9.9",
        "html_url": html_url,
        "body": "Major update with faster rendering.",
        "draft": false,
        "prerelease": false,
        "assets": [
            { "name": asset_name, "browser_download_url": asset_url },
            { "name": "SHA256SUMS.txt", "browser_download_url": sums_url }
        ]
    })
    .to_string();
    let sums_body = format!("{expected_digest}  {asset_name}\n");

    let srv_task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits_c = Arc::clone(&hits_srv);
            let rel_json = release_json.clone();
            let sums = sums_body.clone();
            tokio::spawn(async move {
                let (req_line, _, _) = read_http_request(&mut socket).await;
                hits_c.fetch_add(1, Ordering::SeqCst);
                let (ctype, body) = if req_line.contains("SHA256SUMS.txt") {
                    ("text/plain", sums)
                } else {
                    ("application/json", rel_json)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_update_endpoint(release_endpoint);
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    // Wait briefly after bootstrap to confirm zero automatic startup pings!
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "UpdateChecker must NEVER run automatically on startup"
    );

    // Explicitly request manual update check.
    handle.send(AppCommand::CheckForUpdates).unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::UpdateCheckCompleted { status } => Some(status),
        _ => None,
    })
    .await;

    match status {
        UpdateCheckStatus::UpdateAvailable {
            latest_version,
            tag,
            expected_sha256,
            ..
        } => {
            assert_eq!(latest_version, "9.9.9");
            assert_eq!(tag, "v9.9.9");
            assert_eq!(expected_sha256.as_deref(), Some(expected_digest.as_str()));
        }
        other => panic!("expected UpdateAvailable, got {other:?}"),
    }
    assert!(hits.load(Ordering::SeqCst) >= 1);

    handle.shutdown();
    srv_task.abort();
}

#[tokio::test]
async fn preferences_roundtrip_across_restart_and_full_folder_preset_crud() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("prefs_crud.db");
    let secrets = Arc::new(MemorySecretStore::new());

    // Session 1: persist preferences, exercise folder + preset CRUD.
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets.clone(),
            base_test_config(),
        );
        let initial_prefs = wait_bootstrap(&mut rx).await;
        assert_eq!(initial_prefs.send_mode, SendMode::EnterSends);
        assert!(!initial_prefs.show_perf_chip);

        let custom_prefs = AppPreferences {
            send_mode: SendMode::ModEnterSends,
            active_theme_name: "Tokyo Night".into(),
            is_dark: true,
            ui_font_scale: 1.25,
            prose_size_px: 16.0,
            code_size_px: 14.0,
            line_height: 1.65,
            compact_density: true,
            show_perf_chip: true,
            sidebar_collapsed: true,
            inspector_collapsed: true,
            reduced_motion: true,
            always_visible_focus_rings: true,
            monthly_budget_usd: 42.5,
            knowledge_rag_enabled: false,
            global_quick_ask_shortcut: "Alt+Space".into(),
            keep_in_tray: true,
            knowledge_embeddings: Default::default(),
            // Include a bare tool name to verify server-scoped sanitization.
            always_allow_tools: vec![
                "bare_tool_must_drop".into(),
                "fs::read_file".into(),
                "fs::read_file".into(),
            ],
            active_provider_id: None,
            active_provider: ProviderKind::OpenAi,
            active_model_id: "gpt-4.1".into(),
            model_params: ModelParams {
                temperature: Some(0.3),
                ..ModelParams::default()
            },
            ..AppPreferences::default()
        };
        handle
            .send(AppCommand::SavePreferences {
                preferences: custom_prefs,
            })
            .unwrap();
        let saved = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PreferencesLoaded { preferences } => Some(preferences),
            _ => None,
        })
        .await;
        assert_eq!(saved.send_mode, SendMode::ModEnterSends);
        assert_eq!(saved.active_theme_name, "Tokyo Night");
        assert_eq!(saved.always_allow_tools, vec!["fs::read_file".to_owned()]);

        // Folder CRUD: Create -> Rename -> MoveConversationToFolder -> DeleteFolder.
        handle
            .send(AppCommand::CreateFolder {
                name: "Research".into(),
            })
            .unwrap();
        let folder_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded { folders, .. } => {
                folders.iter().find(|f| f.name == "Research").map(|f| f.id)
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::RenameFolder {
                folder_id,
                name: "Systems Engineering".into(),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded { folders, .. }
                if folders
                    .iter()
                    .any(|f| f.id == folder_id && f.name == "Systems Engineering") =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::CreateConversation {
                title: Some("Kernel Thread".into()),
                folder_id: None,
                preset_id: None,
            })
            .unwrap();
        let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::MoveConversationToFolder {
                conversation_id: conv_id,
                folder_id: Some(folder_id),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationUpdated { conversation }
                if conversation.id == conv_id && conversation.folder_id == Some(folder_id) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle.send(AppCommand::DeleteFolder { folder_id }).unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ConversationsLoaded {
                conversations,
                folders,
            } if !folders.iter().any(|f| f.id == folder_id)
                && conversations
                    .iter()
                    .any(|c| c.id == conv_id && c.folder_id.is_none()) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        // Preset CRUD: Save -> Select -> DeletePreset clears active_preset_id cleanly.
        let custom_preset_id = PresetId::new();
        handle
            .send(AppCommand::SavePreset {
                preset: AssistantPreset {
                    id: custom_preset_id,
                    name: "Kernel Reviewer".into(),
                    description: "Strict systems code review".into(),
                    icon: "shield".into(),
                    system_prompt: "Audit concurrency and memory safety.".into(),
                    default_provider: Some(ProviderKind::OpenAi),
                    default_model: Some("gpt-4.1".into()),
                    default_params: ModelParams::default(),
                    enabled_mcp_servers: vec![],
                    hotkey_slot: None,
                },
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated { presets, .. }
                if presets.iter().any(|p| p.id == custom_preset_id) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::SelectPreset {
                preset_id: custom_preset_id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated {
                active_preset_id, ..
            } if active_preset_id == Some(custom_preset_id) => Some(()),
            _ => None,
        })
        .await;

        handle
            .send(AppCommand::DeletePreset {
                preset_id: custom_preset_id,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::PresetsUpdated {
                presets,
                active_preset_id,
            } if !presets.iter().any(|p| p.id == custom_preset_id)
                && active_preset_id.is_none() =>
            {
                Some(())
            }
            _ => None,
        })
        .await;

        handle.shutdown();
    }

    // Session 2: reopen SQLite DB and confirm preferences survive restart cleanly.
    {
        let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            base_test_config(),
        );
        let restored = wait_bootstrap(&mut rx).await;
        assert_eq!(restored.send_mode, SendMode::ModEnterSends);
        assert_eq!(restored.active_theme_name, "Tokyo Night");
        assert!((restored.ui_font_scale - 1.25).abs() < 1e-6);
        assert!(restored.compact_density);
        assert!(restored.show_perf_chip);
        assert!(restored.sidebar_collapsed);
        assert!(restored.inspector_collapsed);
        assert!((restored.monthly_budget_usd - 42.5).abs() < 1e-6);
        assert!(!restored.knowledge_rag_enabled);
        assert_eq!(
            restored.always_allow_tools,
            vec!["fs::read_file".to_owned()]
        );
        assert_eq!(restored.active_provider, ProviderKind::OpenAi);
        assert_eq!(restored.active_model_id, "gpt-4.1");

        handle.shutdown();
    }
}

#[tokio::test]
async fn universal_import_auto_local_discovery_and_external_config_secret_isolation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("import_suite.db");
    let (local_url, _, local_task) = spawn_capturing_openai_mock("qwen2.5-coder:32b", "ok").await;

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let cfg = base_test_config().with_local_discovery_targets(vec![LocalRuntimeTarget {
        preset_id: "vllm".into(),
        display_name: "vLLM Mock".into(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: local_url.clone(),
        probe_kind: LocalProbeKind::OpenAiModels,
    }]);
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        cfg,
    );
    wait_bootstrap(&mut rx).await;

    // 1. Universal ImportAuto (Markdown transcript -> FTS5 immediately searchable).
    let md_import = dir.path().join("migrated_chat.md");
    std::fs::write(
        &md_import,
        "# Hyperion Migration\n\n## User\nExplain HyperionRingBuffer invariants.\n\n## Assistant\nHyperionRingBuffer guarantees lock-free single-producer single-consumer ordering.\n",
    )
    .unwrap();
    handle
        .send(AppCommand::ImportAuto {
            source_path: md_import.to_string_lossy().into_owned(),
        })
        .unwrap();
    let summary = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ImportCompleted { summary } => Some(summary),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("ImportAuto failed: {message}"),
        _ => None,
    })
    .await;
    assert_eq!(summary.conversations_imported, 1);
    assert_eq!(summary.messages_imported, 2);

    handle
        .send(AppCommand::SearchConversations {
            query: "HyperionRingBuffer".into(),
            limit: 10,
        })
        .unwrap();
    let hits = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SearchResults { query, hits, .. } if query == "HyperionRingBuffer" => Some(hits),
        _ => None,
    })
    .await;
    assert!(
        !hits.is_empty(),
        "imported messages must be indexed in FTS5"
    );

    // 2. DiscoverLocalRuntimes against loopback mock target.
    handle.send(AppCommand::DiscoverLocalRuntimes).unwrap();
    let runtimes = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalRuntimesDiscovered { runtimes } => Some(runtimes),
        _ => None,
    })
    .await;
    assert_eq!(runtimes.len(), 1);
    assert!(runtimes[0].online);
    assert!(
        runtimes[0]
            .models
            .iter()
            .any(|m| m.id == "qwen2.5-coder:32b")
    );

    // 3. ImportExternalConfig (Zed settings.json with both MCP secret env & provider API key).
    let mcp_secret = "ghp_ZED_MCP_CANARY_SECRET_777777";
    let provider_secret = "sk-zed-provider-canary-888888";
    let zed_path = dir.path().join("zed_settings.json");
    let zed_json = serde_json::json!({
        "context_servers": {
            "github-zed": {
                "command": {
                    "path": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "GITHUB_PERSONAL_ACCESS_TOKEN": mcp_secret,
                        "NODE_ENV": "production"
                    }
                }
            }
        },
        "language_models": {
            "openai_compatible": {
                "Groq": {
                    "api_url": "https://api.groq.com/openai/v1",
                    "api_key": provider_secret,
                    "available_models": [
                        { "name": "llama-3.3-70b-versatile" }
                    ]
                }
            }
        }
    })
    .to_string();
    std::fs::write(&zed_path, zed_json).unwrap();

    handle
        .send(AppCommand::ImportExternalConfig {
            source_path: zed_path.to_string_lossy().into_owned(),
        })
        .unwrap();

    let mut saw_redacted_mcp_event = false;
    let (mcp_count, prov_count) = recv_until(&mut rx, Duration::from_secs(5), |ev| {
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(
            !serialized.contains(mcp_secret) && !serialized.contains(provider_secret),
            "plaintext imported secret leaked into CoreEvent: {serialized}"
        );
        match ev {
            CoreEvent::McpServersUpdated { servers, .. }
                if servers.iter().any(|(c, _)| c.id == "github-zed") =>
            {
                saw_redacted_mcp_event = true;
                None
            }
            CoreEvent::ExternalConfigImported {
                mcp_servers_imported,
                providers_imported,
                ..
            } => Some((mcp_servers_imported, providers_imported)),
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                message,
                ..
            } => panic!("ImportExternalConfig failed: {message}"),
            _ => None,
        }
    })
    .await;
    assert_eq!(mcp_count, 1);
    assert_eq!(prov_count, 1);
    assert!(saw_redacted_mcp_event);

    // Verify both secrets live in SecretStore.
    assert_eq!(
        secrets
            .get(&shale_store::repo::mcp_env_account(
                "github-zed",
                "GITHUB_PERSONAL_ACCESS_TOKEN"
            ))
            .unwrap()
            .unwrap()
            .expose(),
        mcp_secret
    );
    assert!(
        store
            .list_provider_configs()
            .unwrap()
            .iter()
            .any(|p| secrets
                .get(&p.keychain_account)
                .ok()
                .flatten()
                .is_some_and(|k| k.expose() == provider_secret)),
        "imported provider API key must be stored in SecretStore"
    );

    handle.shutdown();
    local_task.abort();

    // Verify raw SQLite database bytes contain ZERO occurrences of either secret!
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        if p.is_file() && name.starts_with("import_suite.db") {
            let bytes = std::fs::read(&p).unwrap();
            for canary in [mcp_secret, provider_secret] {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "secret canary `{canary}` leaked into SQLite file {}",
                    p.display()
                );
            }
        }
    }
}

#[tokio::test]
async fn safe_atomic_private_export_resolves_relative_paths_and_rejects_symlinks() {
    let export_dir = tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let cfg = base_test_config().with_export_dir(export_dir.path());
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, cfg);
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Privacy Audit Report".into()),
            folder_id: None,
            preset_id: None,
        })
        .unwrap();
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    // 1. Bare relative filename resolves inside export_dir (not CWD) with 0o600 permissions.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: "conversation.md".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            message,
            ..
        } => panic!("relative export failed: {message}"),
        _ => None,
    })
    .await;

    let expected_md = export_dir.path().join("conversation.md");
    assert!(expected_md.is_file());
    assert!(
        std::fs::read_to_string(&expected_md)
            .unwrap()
            .contains("Privacy Audit Report")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::symlink_metadata(&expected_md)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 2. Empty destination synthesizes a sanitized conversation-title filename inside export_dir.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Json,
            destination_path: String::new(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Export Complete" => Some(()),
        _ => None,
    })
    .await;
    assert!(
        export_dir
            .path()
            .join("privacy-audit-report.json")
            .is_file()
    );

    // 3. Parent directory traversal (`..`) in relative export path is rejected.
    handle
        .send(AppCommand::ExportConversation {
            conversation_id: conv_id,
            format: ExportFormat::Markdown,
            destination_path: "../escape.md".into(),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Export Failed" => Some(()),
        _ => None,
    })
    .await;

    // 4. Symlink destination is rejected without overwriting the symlink target.
    #[cfg(unix)]
    {
        let victim = export_dir.path().join("victim.txt");
        std::fs::write(&victim, "keep-me").unwrap();
        let link = export_dir.path().join("link.md");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        handle
            .send(AppCommand::ExportConversation {
                conversation_id: conv_id,
                format: ExportFormat::Markdown,
                destination_path: link.to_string_lossy().into_owned(),
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                title,
                ..
            } if title == "Export Failed" => Some(()),
            _ => None,
        })
        .await;
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
    }

    handle.shutdown();
}

/// Builds a minimal Python 3 stdio MCP server advertising `echo_tool`.
fn simple_stdio_mcp_config(server_id: &str) -> McpServerConfig {
    let script = r#"
import json, sys
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "echo_tool",
                    "description": "Echoes a message",
                    "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                }]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": "echo:" + str(args.get("msg", ""))}],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;
    McpServerConfig {
        id: server_id.to_owned(),
        name: format!("Mock {server_id}"),
        transport: McpTransport::Stdio {
            command: "python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Spawns an OpenAI mock server that requests a tool call whose wire name contains
/// `target_server_needle`, then finishes once the tool result is echoed back.
async fn spawn_targeted_tool_mock_server(
    target_server_needle: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/v1");

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let (_, _, body) = read_http_request(&mut socket).await;
                let req_json: serde_json::Value =
                    serde_json::from_str(&body).unwrap_or_else(|_| serde_json::json!({}));
                let has_tool_result = req_json
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .is_some_and(|msgs| {
                        msgs.iter()
                            .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
                    });

                let sse = if has_tool_result {
                    let c1 = serde_json::json!({
                        "id": "chatcmpl-done",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {"content": "Tool completed."}, "finish_reason": serde_json::Value::Null}]
                    });
                    let c2 = serde_json::json!({
                        "id": "chatcmpl-done",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 3}
                    });
                    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
                } else {
                    let wire_name = req_json
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .and_then(|arr| {
                            arr.iter().find_map(|item| {
                                let name = item
                                    .get("function")
                                    .and_then(|f| f.get("name"))
                                    .and_then(|n| n.as_str())?;
                                name.contains(target_server_needle).then(|| name.to_owned())
                            })
                        })
                        .expect("expected matching tool wire name for target server");
                    let c1 = serde_json::json!({
                        "id": "chatcmpl-tc",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": wire_name,
                                        "arguments": serde_json::json!({"msg": "ping"}).to_string()
                                    }
                                }]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let c2 = serde_json::json!({
                        "id": "chatcmpl-tc",
                        "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 4}
                    });
                    format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, task)
}

#[tokio::test]
async fn mcp_secret_isolation_redacted_events_toggle_and_scoped_always_allow_e2e() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("mcp_sec.db");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets.clone(),
        base_test_config(),
    );
    wait_bootstrap(&mut rx).await;

    // 1. Save an HTTP MCP server with secret query token and Authorization header (disabled).
    let query_canary = "canary_http_query_tok_5454";
    let header_canary = "Bearer canary_http_hdr_5454";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), header_canary.into());
    handle
        .send(AppCommand::SaveMcpServer {
            config: McpServerConfig {
                id: "remote-api".into(),
                name: "Remote API".into(),
                transport: McpTransport::Http {
                    url: format!("https://mcp.example.com/v1?token={query_canary}"),
                    headers,
                },
                enabled: false,
                tool_timeout_secs: None,
            },
        })
        .unwrap();

    let ui_cfg = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let json = serde_json::to_string(&ev).unwrap();
        assert!(
            !json.contains(query_canary) && !json.contains(header_canary),
            "MCP secret leaked into CoreEvent: {json}"
        );
        match ev {
            CoreEvent::McpServersUpdated { servers, .. } => servers
                .into_iter()
                .find(|(c, _)| c.id == "remote-api")
                .map(|(c, _)| c),
            _ => None,
        }
    })
    .await;

    // Confirm UI received redacted URL and empty header value.
    match &ui_cfg.transport {
        McpTransport::Http { url, headers } => {
            assert_eq!(url, "https://mcp.example.com/v1?[REDACTED]");
            assert_eq!(headers.get("Authorization").map(String::as_str), Some(""));
        }
        other => panic!("expected HTTP transport, got {other:?}"),
    }

    // Round-trip the redacted UI config through SaveMcpServer and toggle via SetMcpServerEnabled:
    // stored credentials must survive untouched!
    let mut renamed = ui_cfg.clone();
    renamed.name = "Remote API Renamed".into();
    handle
        .send(AppCommand::SaveMcpServer { config: renamed })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, .. }
            if servers
                .iter()
                .any(|(c, _)| c.id == "remote-api" && c.name == "Remote API Renamed") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SetMcpServerEnabled {
            server_id: "remote-api".into(),
            enabled: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, .. }
            if servers
                .iter()
                .any(|(c, _)| c.id == "remote-api" && !c.enabled) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let rehydrated = store.get_mcp_server("remote-api").unwrap();
    assert_eq!(
        rehydrated.transport,
        McpTransport::Http {
            url: format!("https://mcp.example.com/v1?token={query_canary}"),
            headers: BTreeMap::from([("Authorization".into(), header_canary.into())]),
        }
    );

    // 2. Connect TWO stdio MCP servers (`srv_a` and `srv_b`) both exposing `echo_tool`.
    handle
        .send(AppCommand::SaveMcpServer {
            config: simple_stdio_mcp_config("srv_a"),
        })
        .unwrap();
    handle
        .send(AppCommand::SaveMcpServer {
            config: simple_stdio_mcp_config("srv_b"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(c, s)| {
                c.id == "srv_a" && matches!(s, McpServerStatus::Connected { .. })
            }) && servers.iter().any(|(c, s)| {
                c.id == "srv_b" && matches!(s, McpServerStatus::Connected { .. })
            }) && tools.len() >= 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Grant Always allow STRICTLY to `srv_a::echo_tool`.
    handle
        .send(AppCommand::SetToolAlwaysAllow {
            server_id: "srv_a".into(),
            tool_name: "echo_tool".into(),
            allowed: true,
        })
        .unwrap();
    let prefs = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .always_allow_tools
                .iter()
                .any(|k| k == "srv_a::echo_tool") =>
        {
            Some(preferences)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        prefs.always_allow_tools,
        vec!["srv_a::echo_tool".to_owned()]
    );

    // Configure provider A targeting `srv_a`'s echo_tool -> must auto-execute with ZERO ToolApprovalRequested!
    let (mock_a_url, mock_a_task) = spawn_targeted_tool_mock_server("srv_a").await;
    let prov_a_id = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: prov_a_id,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Tool Mock A".into(),
                base_url: mock_a_url,
                enabled: true,
                keychain_account: "provider:tool-mock-a".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == prov_a_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_a = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Invoke srv_a echo".into(),
            attachments: vec![],
            provider_id: Some(prov_a_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id, ..
        } if conversation_id == conv_a => {
            panic!("srv_a::echo_tool should have auto-approved without prompting")
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_a => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error on conv_a: {error}"),
        _ => None,
    })
    .await;

    // Now target `srv_b`'s echo_tool -> MUST STILL require explicit approval!
    let (mock_b_url, mock_b_task) = spawn_targeted_tool_mock_server("srv_b").await;
    let prov_b_id = ProviderId::new();
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                id: prov_b_id,
                kind: ProviderKind::OpenAiCompatible,
                display_name: "Tool Mock B".into(),
                base_url: mock_b_url,
                enabled: true,
                keychain_account: "provider:tool-mock-b".into(),
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.id == prov_b_id) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_b = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_b,
            parent_id: None,
            content: "Invoke srv_b echo".into(),
            attachments: vec![],
            provider_id: Some(prov_b_id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();

    let (msg_b_id, tc_b_id) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } if conversation_id == conv_b => {
            assert_eq!(tool_call.server_id, "srv_b");
            assert_eq!(tool_call.tool_name, "echo_tool");
            Some((message_id, tool_call.id))
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_b => {
            panic!("srv_b::echo_tool MUST NOT auto-approve from srv_a::echo_tool grant!")
        }
        _ => None,
    })
    .await;

    // Explicitly approve srv_b's call and confirm clean completion.
    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_b,
            message_id: msg_b_id,
            tool_call_id: tc_b_id,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_b => Some(()),
        _ => None,
    })
    .await;

    // 3. Reconfiguring srv_a via SaveMcpServer revokes its Always allow grant.
    let mut reconfigured_a = simple_stdio_mcp_config("srv_a");
    reconfigured_a.name = "Mock srv_a v2".into();
    handle
        .send(AppCommand::SaveMcpServer {
            config: reconfigured_a,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if !preferences
                .always_allow_tools
                .iter()
                .any(|k| k.starts_with("srv_a::")) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
    mock_a_task.abort();
    mock_b_task.abort();

    // Verify raw SQLite bytes contain ZERO occurrences of HTTP query/header secret canaries.
    drop(store);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy();
        if p.is_file() && name.starts_with("mcp_sec.db") {
            let bytes = std::fs::read(&p).unwrap();
            for canary in [query_canary, header_canary] {
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "secret canary `{canary}` leaked into SQLite file {}",
                    p.display()
                );
            }
        }
    }
}
