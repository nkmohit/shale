//! Wire tests for `OpenAiEmbeddingClient` against a local mock `/v1/embeddings`
//! HTTP server (Ollama / OpenAI-compatible protocol).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use shale_core::provider::SecretKey;
use shale_providers::OpenAiEmbeddingClient;

#[derive(Default)]
struct MockState {
    last_auth: Mutex<Option<String>>,
    last_model: Mutex<Option<String>>,
    last_inputs: Mutex<Vec<String>>,
}

async fn spawn_mock_embeddings_server(handler: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, handler).await;
    });
    (format!("http://{addr}/v1"), handle)
}

#[tokio::test]
async fn openai_embedding_client_orders_vectors_and_sends_bearer_auth() {
    let state = Arc::new(MockState::default());
    let app =
        Router::new()
            .route(
                "/v1/embeddings",
                post(
                    |State(st): State<Arc<MockState>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        if let Some(auth) =
                            headers.get("authorization").and_then(|v| v.to_str().ok())
                        {
                            *st.last_auth.lock().expect("lock") = Some(auth.to_owned());
                        }
                        if let Some(model) = body.get("model").and_then(Value::as_str) {
                            *st.last_model.lock().expect("lock") = Some(model.to_owned());
                        }
                        let inputs: Vec<String> = body
                            .get("input")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        *st.last_inputs.lock().expect("lock") = inputs;

                        // Return items intentionally out of order to verify index sorting.
                        Json(json!({
                            "object": "list",
                            "data": [
                                { "object": "embedding", "index": 1, "embedding": [0.0, 1.0, 0.0] },
                                { "object": "embedding", "index": 0, "embedding": [1.0, 0.0, 0.0] }
                            ]
                        }))
                    },
                ),
            )
            .with_state(Arc::clone(&state));

    let (base_url, server) = spawn_mock_embeddings_server(app).await;
    let client = OpenAiEmbeddingClient::new(
        &base_url,
        "nomic-embed-text",
        Some(SecretKey::new("test-embed-secret".to_owned())),
    )
    .expect("build client");

    let vecs = client
        .embed(&["first passage", "second passage"])
        .await
        .expect("embed batch");
    assert_eq!(vecs.len(), 2);
    assert_eq!(vecs[0], vec![1.0, 0.0, 0.0]);
    assert_eq!(vecs[1], vec![0.0, 1.0, 0.0]);

    assert_eq!(
        state.last_auth.lock().expect("lock").as_deref(),
        Some("Bearer test-embed-secret")
    );
    assert_eq!(
        state.last_model.lock().expect("lock").as_deref(),
        Some("nomic-embed-text")
    );
    assert_eq!(
        *state.last_inputs.lock().expect("lock"),
        vec!["first passage".to_owned(), "second passage".to_owned()]
    );

    server.abort();
}

#[tokio::test]
async fn openai_embedding_client_rejects_mismatched_dimensions_and_http_errors() {
    let bad_dim_app = Router::new().route(
        "/v1/embeddings",
        post(|| async {
            Json(json!({
                "data": [
                    { "index": 0, "embedding": [1.0, 0.0] },
                    { "index": 1, "embedding": [1.0, 0.0, 0.0] }
                ]
            }))
        }),
    );
    let (base_url, server) = spawn_mock_embeddings_server(bad_dim_app).await;
    let client =
        OpenAiEmbeddingClient::new(&base_url, "nomic-embed-text", None).expect("build client");
    let err = client
        .embed(&["a", "b"])
        .await
        .expect_err("mismatched dimensions must error");
    assert!(
        err.to_string()
            .contains("inconsistent embedding dimensionality"),
        "unexpected error: {err}"
    );
    server.abort();

    let err_app = Router::new().route(
        "/v1/embeddings",
        post(|| async { (StatusCode::BAD_REQUEST, "model not found") }),
    );
    let (err_url, err_server) = spawn_mock_embeddings_server(err_app).await;
    let err_client =
        OpenAiEmbeddingClient::new(&err_url, "missing-model", None).expect("build client");
    assert!(err_client.embed(&["hello"]).await.is_err());
    err_server.abort();
}

#[test]
fn openai_embedding_client_validates_config_safely() {
    let pool = shale_providers::HttpClientPool::new();

    // Empty or whitespace endpoint_url must be rejected even when api_key is None
    // (must NOT silently fall back to ProviderKind::Ollama's default URL).
    assert!(matches!(
        OpenAiEmbeddingClient::new("", "nomic-embed-text", None),
        Err(shale_providers::ProviderError::InvalidConfig(_))
    ));
    assert!(matches!(
        OpenAiEmbeddingClient::new("   ", "nomic-embed-text", None),
        Err(shale_providers::ProviderError::InvalidConfig(_))
    ));
    assert!(matches!(
        OpenAiEmbeddingClient::new_with_pool("", "nomic-embed-text", None, &pool),
        Err(shale_providers::ProviderError::InvalidConfig(_))
    ));
    assert!(matches!(
        OpenAiEmbeddingClient::new_with_pool("  \t ", "nomic-embed-text", None, &pool),
        Err(shale_providers::ProviderError::InvalidConfig(_))
    ));

    // Full /v1/embeddings URLs are preserved without duplicating /embeddings.
    let full = OpenAiEmbeddingClient::new(
        "http://127.0.0.1:11434/v1/embeddings",
        "nomic-embed-text",
        None,
    )
    .expect("full /v1/embeddings url");
    assert_eq!(full.endpoint_url(), "http://127.0.0.1:11434/v1/embeddings");

    assert!(OpenAiEmbeddingClient::new("http://127.0.0.1:11434/v1", "", None).is_err());
    assert!(
        OpenAiEmbeddingClient::new(
            "http://example.com/v1",
            "text-embedding-3-small",
            Some(SecretKey::new("sk-secret".to_owned()))
        )
        .is_err()
    );
    assert!(
        OpenAiEmbeddingClient::new("http://user:pass@127.0.0.1:11434/v1", "nomic", None).is_err()
    );
}
