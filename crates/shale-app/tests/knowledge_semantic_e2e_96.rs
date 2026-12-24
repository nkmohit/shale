//! End-to-end integration test for Issue #96:
//! Configures an optional `/v1/embeddings` endpoint in `AppPreferences`,
//! indexes a knowledge folder via `ShaleEngine` against a local mock HTTP
//! `/v1/embeddings` server, verifies paraphrased retrieval finds the right
//! document with zero shared lexical terms, and verifies automatic fallback to
//! built-in lexical retrieval when the embedding endpoint becomes unavailable.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{AppCommand, AppPreferences, CoreEvent, KnowledgeEmbeddingConfig};
use shale_store::{KnowledgeRetrievalMode, MemorySecretStore, Store};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn recv_until<F, T>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> T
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

fn concept_vector(text: &str) -> [f32; 3] {
    let lower = text.to_ascii_lowercase();
    let mut v = [0.05_f32, 0.05, 0.05];
    for kw in ["authenticate", "auth", "login", "oauth", "pkce", "session"] {
        if lower.contains(kw) {
            v[0] += 1.0;
        }
    }
    for kw in ["billing", "invoice", "payment", "stripe", "receipt"] {
        if lower.contains(kw) {
            v[1] += 1.0;
        }
    }
    for kw in ["kubernetes", "deploy", "container", "rollout", "production"] {
        if lower.contains(kw) {
            v[2] += 1.0;
        }
    }
    v
}

/// Longer inputs are rejected with HTTP 400, like a model's token limit.
const MOCK_MAX_INPUT_BYTES: usize = 6_000;

async fn spawn_mock_embedding_http_server()
-> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hits_req = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };

                let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                let content_len: usize = headers_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);

                while buf.len() < header_end + content_len {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }

                let body_bytes = &buf[header_end..buf.len().min(header_end + content_len)];
                let parsed: Value = serde_json::from_slice(body_bytes).unwrap_or_default();
                let inputs: Vec<String> = parsed
                    .get("input")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                hits_req.fetch_add(1, Ordering::SeqCst);

                if inputs.iter().any(|t| t.len() > MOCK_MAX_INPUT_BYTES) {
                    let body = r#"{"error":{"message":"input is too long"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                    return;
                }

                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(idx, text)| {
                        let vec = concept_vector(text);
                        json!({
                            "object": "embedding",
                            "index": idx,
                            "embedding": [vec[0], vec[1], vec[2]]
                        })
                    })
                    .collect();

                let resp_body = serde_json::to_vec(&json!({
                    "object": "list",
                    "data": data
                }))
                .unwrap_or_default();
                let resp_head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp_head.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}/v1"), hits, handle)
}

#[tokio::test]
async fn engine_indexes_and_retrieves_paraphrased_docs_via_mock_http_embeddings_with_fallback() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let docs_dir = dir.path().join("knowledge");
    fs::create_dir_all(&docs_dir).expect("mkdir");

    fs::write(
        docs_dir.join("oauth_login.md"),
        "# Login Architecture\nOur login flow uses OAuth2 PKCE tokens and signed session cookies.\n",
    )
    .expect("write auth doc");
    fs::write(
        docs_dir.join("stripe_billing.md"),
        "# Billing\nAutomated monthly invoices are generated through Stripe.\n",
    )
    .expect("write billing doc");

    let (embed_url, hits, server_handle) = spawn_mock_embedding_http_server().await;

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets)).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );

    // Wait for bootstrap PreferencesLoaded so our SavePreferences runs cleanly after startup.
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    // 1. Configure optional semantic embeddings in persisted preferences.
    let prefs = AppPreferences {
        knowledge_embeddings: KnowledgeEmbeddingConfig {
            enabled: true,
            endpoint_url: embed_url.clone(),
            model: "mock-embed-v1".into(),
        },
        ..AppPreferences::default()
    };
    handle
        .send(AppCommand::SavePreferences {
            preferences: prefs,
            base: None,
        })
        .expect("send SavePreferences");

    // Wait for the Preferences lane to persist ui.preferences.v1 before indexing on Knowledge lane.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(Some(saved)) = store.get_setting_json::<AppPreferences>("ui.preferences.v1")
                && saved.knowledge_embeddings.is_configured()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for SavePreferences persistence");

    // Dropping the folder must not send its text to the endpoint before the user confirms.
    handle
        .send(AppCommand::AttachFiles {
            target: shale_core::ComposerTarget {
                window_id: shale_core::WindowId::new(),
                conversation_id: None,
            },
            paths: vec![docs_dir.to_string_lossy().into_owned()],
        })
        .expect("send AttachFiles");
    let proposal = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderProposed { proposal, .. } => Some(proposal),
        _ => None,
    })
    .await;
    assert_eq!(proposal.file_count, 2);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(
        store
            .list_knowledge_folders()
            .expect("list folders")
            .is_empty()
    );

    // 2. Add & index folder through ShaleEngine.
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("send AddKnowledgeFolder");

    let folder_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            folder_id,
            files_indexed,
            ..
        } => {
            assert_eq!(files_indexed, 2);
            Some(folder_id)
        }
        _ => None,
    })
    .await;

    assert!(
        hits.load(Ordering::SeqCst) >= 2,
        "expected mock /v1/embeddings server to receive indexing requests"
    );

    // 3. Query with semantic vector from the same mock endpoint: zero-overlap paraphrase
    // ("how do we authenticate users") must rank oauth_login.md #1.
    let client = shale_providers::OpenAiEmbeddingClient::new(&embed_url, "mock-embed-v1", None)
        .expect("client");
    let q_vecs = client
        .embed(&["how do we authenticate users"])
        .await
        .expect("embed query");
    let sem_res = store
        .query_knowledge_with_semantic_vector(
            None,
            "how do we authenticate users",
            3,
            Some(("mock-embed-v1", &q_vecs[0])),
        )
        .expect("semantic query");
    assert_eq!(
        sem_res.retrieval_mode,
        KnowledgeRetrievalMode::SemanticHybrid {
            model_id: "mock-embed-v1".into()
        }
    );
    assert_eq!(sem_res.passages[0].relative_path, "oauth_login.md");

    // 4. Shut down mock embedding server and trigger Reindex: must succeed via
    // automatic lexical fallback without error!
    server_handle.abort();
    fs::write(
        docs_dir.join("fallback_doc.md"),
        "Offline lexical fallback keeps exact keyword retrieval working.\n",
    )
    .expect("write fallback doc");
    handle
        .send(AppCommand::ReindexKnowledgeFolder { folder_id })
        .expect("send ReindexKnowledgeFolder");

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed { files_indexed, .. } if files_indexed >= 1 => Some(()),
        _ => None,
    })
    .await;

    let lex_res = store
        .query_knowledge(None, "Offline lexical fallback", 3)
        .expect("lexical fallback query");
    assert_eq!(
        lex_res.retrieval_mode,
        KnowledgeRetrievalMode::LexicalHybrid
    );
    assert_eq!(lex_res.passages[0].relative_path, "fallback_doc.md");

    handle.shutdown();
}

/// Issue #459: a chunk the endpoint rejects must be reported, and must not cost
/// later files their semantic vectors.
#[tokio::test]
async fn rejected_chunk_is_reported_and_later_files_keep_semantic_vectors() {
    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("knowledge");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(docs_dir.join("a.md"), "Login flow.\n").expect("write");
    fs::write(docs_dir.join("b.json"), "x".repeat(7_000)).expect("write");
    fs::write(docs_dir.join("c.md"), "Billing flow.\n").expect("write");

    let (embed_url, _hits, server) = spawn_mock_embedding_http_server().await;
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), Arc::clone(&secrets)).expect("open store"),
    );
    let preferences = |enabled| AppPreferences {
        knowledge_embeddings: KnowledgeEmbeddingConfig {
            enabled,
            endpoint_url: embed_url.clone(),
            model: "mock-embed-v1".into(),
        },
        ..AppPreferences::default()
    };
    // Stored before the engine starts: saving through the engine would queue a
    // folder refresh that could run at any point relative to the commands below.
    store
        .set_setting_json("ui.preferences.v1", &preferences(true))
        .expect("store preferences");
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("send AddKnowledgeFolder");

    let counts = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            semantic_chunks_embedded,
            semantic_chunks_failed,
            ..
        } => Some((semantic_chunks_embedded, semantic_chunks_failed)),
        _ => None,
    })
    .await;
    assert_eq!(counts, (2, 1));

    let coverage = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } => folders
            .first()
            .map(|f| (f.chunk_count, f.semantic_chunk_count)),
        _ => None,
    })
    .await;
    assert_eq!(coverage, (3, Some(2)));

    // Turning embeddings off refreshes the cards without a reindex.
    handle
        .send(AppCommand::SavePreferences {
            preferences: preferences(false),
            base: None,
        })
        .expect("send SavePreferences");
    let coverage = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFoldersUpdated { folders } => {
            folders.first().map(|f| f.semantic_chunk_count)
        }
        _ => None,
    })
    .await;
    assert_eq!(coverage, None);

    handle.shutdown();
    server.abort();
}

async fn spawn_mock_chat_sse_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind chat");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let sse = concat!(
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

async fn wait_for_preferences_endpoint(store: &Arc<Store>, expected_endpoint: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(Some(saved)) = store.get_setting_json::<AppPreferences>("ui.preferences.v1")
                && saved.knowledge_embeddings.endpoint_url == expected_endpoint
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for SavePreferences persistence");
}

#[tokio::test]
async fn stream_skips_embeddings_http_when_no_enabled_or_matching_semantic_chunks() {
    use shale_core::MessageStatus;
    use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind};

    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("lexical_only.md"),
        "Lexical document without semantic vectors.\n",
    )
    .expect("write doc");

    let (embed_url, embed_hits, embed_server) = spawn_mock_embedding_http_server().await;
    let (chat_url, chat_server) = spawn_mock_chat_sse_server().await;

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets)).expect("open store"));
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = chat_url;
    store.upsert_provider_config(&cfg).expect("upsert provider");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    // Configure semantic embeddings pointing to mock server.
    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                knowledge_embeddings: KnowledgeEmbeddingConfig {
                    enabled: true,
                    endpoint_url: embed_url.clone(),
                    model: "mock-embed-v1".into(),
                },
                ..AppPreferences::default()
            },
        })
        .expect("send SavePreferences");
    wait_for_preferences_endpoint(&store, &embed_url).await;

    handle
        .send(AppCommand::CreateConversation {
            title: None,
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create conv");
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    // 1. With 0 enabled knowledge folders, sending a message with use_knowledge=true
    // must NOT transmit the prompt to /v1/embeddings.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Private prompt with zero folders enabled".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-chat".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send msg 1");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status,
            ..
        } if conversation_id == conv_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(
        embed_hits.load(Ordering::SeqCst),
        0,
        "must not call /v1/embeddings when 0 folders are enabled"
    );

    // 2. Add a folder indexed lexically only (no matching semantic_model chunks).
    let folder = store
        .add_knowledge_folder("Lexical Only", &docs_dir)
        .expect("add folder");
    store
        .index_knowledge_folder(&folder.id)
        .expect("lexical index");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Lexical document query".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-chat".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send msg 2");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status,
            ..
        } if conversation_id == conv_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(
        embed_hits.load(Ordering::SeqCst),
        0,
        "must not call /v1/embeddings when no enabled folder has matching semantic_model chunks"
    );

    embed_server.abort();
    chat_server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn stream_cancel_aborts_hanging_embedding_request_immediately() {
    use shale_core::MessageStatus;
    use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind};
    use tokio::sync::Notify;

    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("auth.md"),
        "OAuth2 login flow and session tokens.\n",
    )
    .expect("write doc");

    let (embed_url, _hits, embed_server) = spawn_mock_embedding_http_server().await;
    let (chat_url, chat_server) = spawn_mock_chat_sse_server().await;

    // Hanging /v1/embeddings server that signals when a request arrives, then stalls.
    let hang_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hang");
    let hang_addr = hang_listener.local_addr().expect("hang addr");
    let hang_url = format!("http://{hang_addr}/v1");
    let request_arrived = Arc::new(Notify::new());
    let request_arrived_bg = Arc::clone(&request_arrived);
    let hang_server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = hang_listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            request_arrived_bg.notify_one();
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets)).expect("open store"));
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = chat_url;
    store.upsert_provider_config(&cfg).expect("upsert provider");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    // 1. Index a folder with semantic vectors for "mock-embed-v1".
    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                knowledge_embeddings: KnowledgeEmbeddingConfig {
                    enabled: true,
                    endpoint_url: embed_url.clone(),
                    model: "mock-embed-v1".into(),
                },
                ..AppPreferences::default()
            },
        })
        .expect("save prefs 1");
    wait_for_preferences_endpoint(&store, &embed_url).await;

    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("add folder");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            files_indexed: 1, ..
        } => Some(()),
        _ => None,
    })
    .await;

    // 2. Point embeddings at the hanging server (keeping same model_id so chunks match).
    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                knowledge_embeddings: KnowledgeEmbeddingConfig {
                    enabled: true,
                    endpoint_url: hang_url.clone(),
                    model: "mock-embed-v1".into(),
                },
                ..AppPreferences::default()
            },
        })
        .expect("save prefs 2");
    wait_for_preferences_endpoint(&store, &hang_url).await;

    handle
        .send(AppCommand::CreateConversation {
            title: None,
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create conv");
    let conv_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    // 3. Send message, wait for hanging /v1/embeddings request to arrive, then cancel.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "How does OAuth2 login work?".into(),
            attachments: Vec::new(),
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-chat".into(),
            params: ModelParams::default(),
            use_knowledge: true,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send msg");

    tokio::time::timeout(Duration::from_secs(3), request_arrived.notified())
        .await
        .expect("timed out waiting for hanging embedding request");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: None,
        })
        .expect("cancel stream");

    // Must cancel promptly (well under the 30s HTTP timeout).
    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status,
            ..
        } if conversation_id == conv_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        _ => None,
    })
    .await;

    hang_server.abort();
    embed_server.abort();
    chat_server.abort();
    handle.shutdown();
}

/// Issue #464: a turn that must stay local never sends its text to a hosted embeddings address.
/// The built-in lexical search answers instead.
#[tokio::test]
async fn local_only_turns_never_use_a_hosted_embeddings_address() {
    use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind};
    use shale_core::{EndpointClass, MessageStatus, Role, endpoint_class};

    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(
        docs_dir.join("auth.md"),
        "OAuth2 login flow and session tokens.\n",
    )
    .expect("write doc");

    let (local_url, embed_hits, embed_server) = spawn_mock_embedding_http_server().await;
    // The same server. This spelling of 127.0.0.1 is not plainly local, so it counts as hosted.
    let hosted_url = local_url.replace("127.0.0.1", "127.1");
    assert_eq!(endpoint_class(&local_url), EndpointClass::Local);
    assert_eq!(endpoint_class(&hosted_url), EndpointClass::Hosted);
    let (chat_url, chat_server) = spawn_mock_chat_sse_server().await;

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), Arc::clone(&secrets)).expect("open store"),
    );
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = chat_url;
    store.upsert_provider_config(&cfg).expect("upsert provider");
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { .. }).then_some(())
    })
    .await;
    let use_embeddings_at = |endpoint_url: &str| {
        handle
            .send(AppCommand::SavePreferences {
                preferences: AppPreferences {
                    knowledge_embeddings: KnowledgeEmbeddingConfig {
                        enabled: true,
                        endpoint_url: endpoint_url.into(),
                        model: "mock-embed-v1".into(),
                    },
                    ..AppPreferences::default()
                },
                base: None,
            })
            .expect("save preferences");
    };

    // Indexing is a separate action and still uses the hosted address.
    use_embeddings_at(&hosted_url);
    wait_for_preferences_endpoint(&store, &hosted_url).await;
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("add folder");
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            CoreEvent::KnowledgeFolderIndexed {
                files_indexed: 1,
                ..
            }
        )
        .then_some(())
    })
    .await;
    let hits_of_indexing = embed_hits.load(Ordering::SeqCst);
    assert!(hits_of_indexing > 0);

    handle
        .send(AppCommand::CreateConversation {
            title: None,
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("create conversation");
    let conversation_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;

    let params = |local_only| ModelParams {
        local_only,
        ..ModelParams::default()
    };
    let send = |content: &str, parent_id, local_only| AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
        conversation_id,
        parent_id,
        content: content.into(),
        attachments: Vec::new(),
        provider_id: Some(cfg.id),
        provider: ProviderKind::OpenAiCompatible,
        model_id: "mock-chat".into(),
        params: params(local_only),
        use_knowledge: true,
    };
    let question = "OAuth2 login flow";

    // Runs a turn until it is complete and returns how many sources it got.
    let mut run = async |command| {
        handle.send(command).expect("send command");
        let mut sources = 0;
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::KnowledgeCitationsLoaded { citations, .. } => {
                sources = citations.len();
                None
            }
            CoreEvent::StreamFinished {
                message_id, status, ..
            } => {
                assert_eq!(status, MessageStatus::Complete);
                Some(message_id)
            }
            CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
            _ => None,
        })
        .await;
        sources
    };

    assert_eq!(run(send(question, None, true)).await, 1, "send");
    let tree = store.load_tree(conversation_id).expect("load tree");
    let message_id = |role| {
        tree.all_messages()
            .find(|m| m.role == role)
            .expect("message")
            .id
    };
    let assistant_id = message_id(Role::Assistant);
    for (label, command) in [
        ("continue", send(question, Some(assistant_id), true)),
        (
            "edit",
            AppCommand::EditAndBranch {
                preset_id: shale_core::ActivePreset::None,
                conversation_id,
                target_message_id: message_id(Role::User),
                new_content: format!("{question} again"),
                attachments: Vec::new(),
                provider_id: Some(cfg.id),
                provider: ProviderKind::OpenAiCompatible,
                model_id: "mock-chat".into(),
                params: params(true),
                use_knowledge: true,
            },
        ),
        (
            "regenerate",
            AppCommand::Regenerate {
                preset_id: shale_core::ActivePreset::None,
                conversation_id,
                assistant_message_id: assistant_id,
                provider_id: Some(cfg.id),
                provider: ProviderKind::OpenAiCompatible,
                model_id: "mock-chat".into(),
                params: params(true),
                use_knowledge: true,
            },
        ),
    ] {
        assert_eq!(run(command).await, 1, "{label}");
    }
    assert_eq!(
        embed_hits.load(Ordering::SeqCst),
        hits_of_indexing,
        "no text of a local-only turn may reach the hosted address"
    );

    // A turn without the mark uses the hosted address, and a marked one a local address.
    run(send(question, None, false)).await;
    assert_eq!(embed_hits.load(Ordering::SeqCst), hits_of_indexing + 1);
    use_embeddings_at(&local_url);
    wait_for_preferences_endpoint(&store, &local_url).await;
    run(send(question, None, true)).await;
    assert_eq!(embed_hits.load(Ordering::SeqCst), hits_of_indexing + 2);

    embed_server.abort();
    chat_server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn resolve_knowledge_embedder_attaches_keychain_secret_for_full_embeddings_url() {
    use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
    use std::sync::Mutex;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen_auth_bg = Arc::clone(&seen_auth);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let auth_slot = Arc::clone(&seen_auth_bg);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers_str = String::from_utf8_lossy(&buf[..header_end]);
                for line in headers_str.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("authorization")
                    {
                        *auth_slot.lock().expect("lock") = Some(v.trim().to_owned());
                    }
                }
                let resp_body = serde_json::to_vec(&json!({
                    "object": "list",
                    "data": [{ "object": "embedding", "index": 0, "embedding": [1.0, 0.0, 0.0] }]
                }))
                .unwrap_or_default();
                let resp_head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                let _ = stream.write_all(resp_head.as_bytes()).await;
                let _ = stream.write_all(&resp_body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(docs_dir.join("doc.md"), "Keychain bearer auth test.\n").expect("write");

    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets)).expect("open store"));

    let base_url = format!("http://{addr}/v1");
    let full_embeddings_url = format!("http://{addr}/v1/embeddings");

    // First matching provider config has NO keychain secret; second HAS one.
    // find_map must skip the keyless config and find the second config's secret.
    let mut cfg_no_key = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg_no_key.base_url = base_url.clone();
    store
        .upsert_provider_config(&cfg_no_key)
        .expect("upsert keyless provider");

    let mut cfg_with_key = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg_with_key.base_url = base_url;
    store
        .upsert_provider_config(&cfg_with_key)
        .expect("upsert keyed provider");
    secrets
        .set(
            &cfg_with_key.keychain_account,
            &SecretKey::new("sk-full-url-secret".to_owned()),
        )
        .expect("set secret");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                knowledge_embeddings: KnowledgeEmbeddingConfig {
                    enabled: true,
                    endpoint_url: full_embeddings_url.clone(),
                    model: "mock-embed-v1".into(),
                },
                ..AppPreferences::default()
            },
        })
        .expect("save prefs");
    wait_for_preferences_endpoint(&store, &full_embeddings_url).await;

    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("add folder");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            files_indexed: 1, ..
        } => Some(()),
        _ => None,
    })
    .await;

    assert_eq!(
        seen_auth.lock().expect("lock").as_deref(),
        Some("Bearer sk-full-url-secret"),
        "resolve_knowledge_embedder must strip /embeddings when matching provider base_url and attach keychain Bearer token"
    );

    server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn test_embeddings_command_reports_dimensions_or_the_error_without_saving() {
    use shale_core::NotificationLevel;

    let (embed_url, _hits, server) = spawn_mock_embedding_http_server().await;
    let server_root = embed_url.trim_end_matches("/v1").to_owned();

    let dir = TempDir::new().expect("tempdir");
    let docs_dir = dir.path().join("docs");
    fs::create_dir_all(&docs_dir).expect("mkdir");
    fs::write(docs_dir.join("doc.md"), "Indexed without vectors.\n").expect("write");
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(
        Store::open(dir.path().join("shale.db"), Arc::clone(&secrets)).expect("open store"),
    );
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: Duration::from_secs(60),
            ..EngineConfig::default()
        },
    );
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    // Rejected while building the client, so nothing contacts this port.
    let native_api = "http://127.0.0.1:11434/api";
    let config = |endpoint_url: &str| KnowledgeEmbeddingConfig {
        enabled: true,
        endpoint_url: endpoint_url.to_owned(),
        model: "mock-embed-v1".into(),
    };
    for (endpoint, level, expected) in [
        // The server root is enough: `/v1/embeddings` is filled in.
        (
            server_root.clone(),
            NotificationLevel::Success,
            format!("3-dimensional vectors from {server_root}/v1/embeddings"),
        ),
        (
            native_api.to_owned(),
            NotificationLevel::Error,
            "`/v1`".to_owned(),
        ),
    ] {
        handle
            .send(AppCommand::TestKnowledgeEmbeddings {
                config: config(&endpoint),
            })
            .expect("send TestKnowledgeEmbeddings");
        let (got_level, message) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification {
                level,
                title,
                message,
                ..
            } if title.starts_with("Embeddings Test") => Some((level, message)),
            _ => None,
        })
        .await;
        assert_eq!(got_level, level, "{endpoint}: {message}");
        assert!(message.contains(&expected), "{endpoint}: {message}");
    }
    let saved = store
        .get_setting_json::<AppPreferences>("ui.preferences.v1")
        .expect("read preferences")
        .unwrap_or_default();
    assert!(saved.knowledge_embeddings.endpoint_url.is_empty());

    // Indexing with a rejected endpoint says so instead of silently producing
    // no vectors, and still indexes lexically.
    handle
        .send(AppCommand::SavePreferences {
            base: None,
            preferences: AppPreferences {
                knowledge_embeddings: config(native_api),
                ..AppPreferences::default()
            },
        })
        .expect("save prefs");
    wait_for_preferences_endpoint(&store, native_api).await;
    handle
        .send(AppCommand::AddKnowledgeFolder {
            path: docs_dir.to_string_lossy().into_owned(),
        })
        .expect("add folder");
    let warning = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, message, .. }
            if title == "Semantic Embeddings Unavailable" =>
        {
            Some(message)
        }
        _ => None,
    })
    .await;
    assert!(warning.contains("/v1"), "{warning}");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::KnowledgeFolderIndexed {
            files_indexed: 1, ..
        } => Some(()),
        _ => None,
    })
    .await;

    server.abort();
    handle.shutdown();
}
