//! End-to-end integration test for Issue #96:
//! Configures an optional `/v1/embeddings` endpoint in `AppPreferences`,
//! indexes a knowledge folder via `ShaleEngine` against a local mock HTTP
//! `/v1/embeddings` server, verifies paraphrased retrieval finds the right
//! document with zero shared lexical terms, and verifies automatic fallback to
//! built-in lexical retrieval when the embedding endpoint becomes unavailable.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{AppCommand, AppPreferences, CoreEvent, KnowledgeEmbeddingConfig};
use shale_store::{KnowledgeRetrievalMode, MemorySecretStore, Store};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
        .send(AppCommand::SavePreferences { preferences: prefs })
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
