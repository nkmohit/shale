//! A base URL without an API version is tried with the version first and as
//! typed only after a 404, and the form that worked is remembered.

use super::*;

use axum::extract::Request;
use shale_core::provider::ModelInfo;
use shale_providers::{HttpClientPool, LlmProvider, OpenAiEmbeddingClient};

const ANTHROPIC_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);
const GEMINI_SSE: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}],\"role\":\"model\"},\"finishReason\":\"STOP\"}]}\n\n";

const ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";
const GEMINI_MODEL: &str = "gemini-2.5-pro";
const GEMINI_ACTION: &str = "models/gemini-2.5-pro:streamGenerateContent";

/// Serves only `routes` (path, status, content type, body), answers 404 to
/// everything else, and records the path of every request.
async fn spawn_recording(
    routes: Vec<(String, u16, &'static str, String)>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let paths = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&paths);
    let routes = Arc::new(routes);
    let app = Router::new().fallback(move |request: Request| {
        let (recorded, routes) = (Arc::clone(&recorded), Arc::clone(&routes));
        async move {
            let path = request.uri().path().to_owned();
            recorded.lock().await.push(path.clone());
            let (status, content_type, body) = routes
                .iter()
                .find(|(route, ..)| *route == path)
                .map_or((404, "text/plain", format!("no route {path}")), |r| {
                    (r.1, r.2, r.3.clone())
                });
            Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(Body::from(body))
                .expect("response")
        }
    });
    (spawn_mock(app).await, paths)
}

fn sse_route(path: &str, body: &str) -> (String, u16, &'static str, String) {
    (path.to_owned(), 200, "text/event-stream", body.to_owned())
}

fn json_route(path: &str, body: Value) -> (String, u16, &'static str, String) {
    (path.to_owned(), 200, "application/json", body.to_string())
}

fn provider(kind: ProviderKind, base: String) -> Arc<dyn LlmProvider> {
    build_provider(&provider_cfg(kind, base), Some(SecretKey::new("test-key"))).expect("provider")
}

async fn chat(provider: &Arc<dyn LlmProvider>, model: &str) -> Result<(), ProviderError> {
    let prompt = user_msg(ConversationId::new(), "hi");
    let request = ChatRequest::new(model, vec![prompt], ModelParams::default());
    provider
        .stream_chat(request, CancellationToken::new())
        .await
        .map(|_| ())
}

async fn take(paths: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    std::mem::take(&mut *paths.lock().await)
}

#[tokio::test]
async fn versionless_gateways_answer_after_one_404_and_are_remembered() {
    let (base, paths) = spawn_recording(vec![
        sse_route("/claude/messages", ANTHROPIC_SSE),
        json_route(
            "/claude/models",
            json!({ "data": [{ "id": "claude-gateway" }] }),
        ),
        sse_route(&format!("/gem/{GEMINI_ACTION}"), GEMINI_SSE),
        json_route(
            "/gem/models",
            json!({ "models": [{
                "name": "models/gemini-gateway",
                "supportedGenerationMethods": ["generateContent"]
            }] }),
        ),
    ])
    .await;

    for (kind, prefix, version, model, action, listed) in [
        (
            ProviderKind::Anthropic,
            "/claude",
            "v1",
            ANTHROPIC_MODEL,
            "messages",
            "claude-gateway",
        ),
        (
            ProviderKind::Google,
            "/gem",
            "v1beta",
            GEMINI_MODEL,
            GEMINI_ACTION,
            "gemini-gateway",
        ),
    ] {
        let client = provider(kind, format!("{base}{prefix}"));
        chat(&client, model).await.expect("first chat");
        chat(&client, model).await.expect("second chat");
        assert_eq!(
            take(&paths).await,
            [
                format!("{prefix}/{version}/{action}"),
                format!("{prefix}/{action}"),
                format!("{prefix}/{action}"),
            ],
            "{kind:?} chat"
        );

        let models: Vec<ModelInfo> = client.list_models().await.expect("models");
        assert!(
            models.iter().any(|m| m.id == listed),
            "{kind:?}: {models:?}"
        );
        assert!(client.health_check().await.expect("health"));
        assert_eq!(
            take(&paths).await,
            [
                format!("{prefix}/{version}/models"),
                format!("{prefix}/models"),
                format!("{prefix}/models"),
            ],
            "{kind:?} models"
        );
    }
}

/// The versioned form wins when it exists, and the model list, which some
/// gateways serve elsewhere, does not decide where chat goes.
#[tokio::test]
async fn versioned_chat_is_unaffected_by_a_versionless_model_list() {
    let (base, paths) = spawn_recording(vec![
        sse_route("/v1/messages", ANTHROPIC_SSE),
        json_route("/models", json!({ "data": [{ "id": "claude-gateway" }] })),
    ])
    .await;
    let client = provider(ProviderKind::Anthropic, base);
    client.list_models().await.expect("models");
    take(&paths).await;
    chat(&client, ANTHROPIC_MODEL).await.expect("chat");
    assert_eq!(take(&paths).await, ["/v1/messages"]);
}

#[tokio::test]
async fn fallback_errors_name_the_form_that_exists() {
    // Neither form exists: the first error is reported.
    let (base, paths) = spawn_recording(vec![]).await;
    let client = provider(ProviderKind::Anthropic, base);
    let err = chat(&client, ANTHROPIC_MODEL).await.expect_err("no route");
    assert!(err.to_string().contains("no route /v1/messages"), "{err}");
    assert_eq!(take(&paths).await, ["/v1/messages", "/messages"]);

    // A web page is not an answer from the API.
    let page = (
        "/messages".to_owned(),
        200,
        "text/html",
        "<html>".to_owned(),
    );
    let (base, _) = spawn_recording(vec![page]).await;
    let client = provider(ProviderKind::Anthropic, base);
    let err = chat(&client, ANTHROPIC_MODEL).await.expect_err("web page");
    assert!(err.to_string().contains("no route /v1/messages"), "{err}");

    // The typed form exists and rejects the request: its reason is reported.
    let denied = (
        "/messages".to_owned(),
        401,
        "application/json",
        "{}".to_owned(),
    );
    let (base, _) = spawn_recording(vec![denied]).await;
    let client = provider(ProviderKind::Anthropic, base);
    let err = chat(&client, ANTHROPIC_MODEL).await.expect_err("bad key");
    assert!(matches!(err, ProviderError::Auth { .. }), "{err}");
}

/// Only a 404 means that the path is wrong. Any other failure is final, and a
/// base that already names a version has nothing to fall back to.
#[tokio::test]
async fn other_failures_and_versioned_bases_are_not_retried() {
    let failing = (
        "/v1/messages".to_owned(),
        403,
        "application/json",
        "{}".to_owned(),
    );
    let (base, paths) = spawn_recording(vec![failing, sse_route("/messages", ANTHROPIC_SSE)]).await;
    let client = provider(ProviderKind::Anthropic, base);
    chat(&client, ANTHROPIC_MODEL).await.expect_err("forbidden");
    assert_eq!(take(&paths).await, ["/v1/messages"]);

    let (base, paths) = spawn_recording(vec![]).await;
    let client = provider(ProviderKind::Anthropic, format!("{base}/v1"));
    chat(&client, ANTHROPIC_MODEL).await.expect_err("missing");
    assert_eq!(take(&paths).await, ["/v1/messages"]);
}

#[tokio::test]
async fn vertex_publisher_base_behind_a_prefix_is_used_as_typed() {
    let prefix = "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google";
    let action = format!("{prefix}/{GEMINI_ACTION}");
    let (base, paths) = spawn_recording(vec![sse_route(&action, GEMINI_SSE)]).await;
    let client = provider(ProviderKind::Google, format!("{base}{prefix}"));
    chat(&client, GEMINI_MODEL).await.expect("vertex chat");
    assert_eq!(take(&paths).await, [action]);
}

/// The engine builds a new embedding client for every chat turn, so the pool
/// has to carry what the first one learned.
#[tokio::test]
async fn root_embeddings_server_is_remembered_across_pooled_clients() {
    let vectors = json!({ "data": [{ "index": 0, "embedding": [1.0, 0.0] }] });
    let (base, paths) = spawn_recording(vec![
        json_route("/embeddings", vectors.clone()),
        json_route("/api/embeddings", vectors),
    ])
    .await;
    let pool = HttpClientPool::new();
    for expected in [vec!["/v1/embeddings", "/embeddings"], vec!["/embeddings"]] {
        let client = OpenAiEmbeddingClient::new_with_pool(&base, "m", None, &pool).expect("client");
        assert_eq!(client.embed(&["x"]).await.expect("embed").len(), 1);
        assert_eq!(client.endpoint_url(), format!("{base}/embeddings"));
        assert_eq!(take(&paths).await, expected);
    }

    // Open WebUI's OpenAI-compatible `/api`.
    let client = OpenAiEmbeddingClient::new(&format!("{base}/api"), "m", None).expect("client");
    client.embed(&["x"]).await.expect("embed under /api");
    assert_eq!(take(&paths).await, ["/api/embeddings"]);
}

/// A server replaced under the same URL is found again after one failure.
#[tokio::test]
async fn a_404_on_the_remembered_form_forgets_it() {
    let vectors = json!({ "data": [{ "index": 0, "embedding": [1.0, 0.0] }] });
    let versioned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serves_versioned = Arc::clone(&versioned);
    let app = Router::new().fallback(move |request: Request| {
        let current = if serves_versioned.load(Ordering::SeqCst) {
            "/v1/embeddings"
        } else {
            "/embeddings"
        };
        let found = request.uri().path() == current;
        let vectors = vectors.clone();
        async move {
            if found {
                axum::Json(vectors).into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            }
        }
    });
    let base = spawn_mock(app).await;
    let client = OpenAiEmbeddingClient::new(&base, "m", None).expect("client");
    client.embed(&["x"]).await.expect("root form");
    versioned.store(true, Ordering::SeqCst);
    client
        .embed(&["x"])
        .await
        .expect_err("remembered form is gone");
    client.embed(&["x"]).await.expect("versioned form");
    assert_eq!(client.endpoint_url(), format!("{base}/v1/embeddings"));
}

/// Ollama's native reply under `/api` on an unknown host points to `/v1`.
#[tokio::test]
async fn native_ollama_reply_explains_the_v1_url() {
    let (base, _) = spawn_recording(vec![json_route(
        "/api/embeddings",
        json!({ "embedding": [] }),
    )])
    .await;
    let client = OpenAiEmbeddingClient::new(&format!("{base}/api"), "m", None).expect("client");
    let err = client.embed(&["x"]).await.expect_err("native schema");
    assert!(err.to_string().contains("`/v1`"), "{err}");
}
