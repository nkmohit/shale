//! Image generation through `/images/generations` and Gemini `inlineData` parts.
//!
//! Every test runs against a local `axum` server on `127.0.0.1:0`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse as _;
use axum::routing::{get, post};
use futures::StreamExt as _;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};
use shale_core::tree::{Attachment, AttachmentKind, Message};
use shale_core::{decode_base64, encode_base64};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, LlmProvider, MAX_IMAGE_BYTES, ProviderError,
    StreamPart, build_provider, coalesce_stream,
};
use tokio_util::sync::CancellationToken;

/// A 1x1 PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89\0\0\0\rIDATx\xdacd\xf8\xcfP\x0f\0\x03\x86\x01\x80Z4}k\0\0\0\0IEND\xaeB`\x82";

/// A valid PNG header for 65,000 x 65,000 pixels in a file of 68 bytes.
const HUGE_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAA/egAAP3oAQAAAACKLOSnAAAACElEQVR4nAMAAAAAAUgGidIAAAAASUVORK5CYII=";

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn provider(kind: ProviderKind, base_url: String) -> Arc<dyn LlmProvider> {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    build_provider(&cfg, Some(SecretKey::new("sk-image-secret-415"))).expect("provider")
}

fn request(model: &str) -> ChatRequest {
    let msg = Message::user(ConversationId::new(), None, "a paper boat");
    ChatRequest::new(model, vec![msg], ModelParams::default())
}

async fn run(
    provider: &Arc<dyn LlmProvider>,
    req: ChatRequest,
) -> Result<Vec<StreamPart>, ProviderError> {
    provider
        .stream_chat(req, CancellationToken::new())
        .await?
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect()
}

fn images(parts: &[StreamPart]) -> Vec<&Attachment> {
    parts
        .iter()
        .filter_map(|part| match part {
            StreamPart::Image(att) => Some(att.as_ref()),
            _ => None,
        })
        .collect()
}

/// Serves one fixed `/v1/images/generations` reply.
async fn serve_reply(reply: Value) -> String {
    serve(Router::new().route(
        "/v1/images/generations",
        post(move || {
            let reply = reply.clone();
            async move { axum::Json(reply) }
        }),
    ))
    .await
}

#[tokio::test]
async fn b64_json_reply_becomes_an_image_attachment_with_usage() {
    let seen: Arc<Mutex<Option<Value>>> = Arc::default();
    let captured = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/images/generations",
        post(
            move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                assert_eq!(headers["authorization"], "Bearer sk-image-secret-415");
                *captured.lock().unwrap() = Some(body);
                async {
                    axum::Json(json!({
                        "data": [{ "b64_json": encode_base64(PNG) }],
                        "usage": { "input_tokens": 1_000, "output_tokens": 1_000 },
                    }))
                }
            },
        ),
    );
    let provider = provider(ProviderKind::OpenAi, format!("{}/v1", serve(app).await));
    let stream = provider
        .stream_chat(request("gpt-image-1"), CancellationToken::new())
        .await
        .expect("stream");
    let events: Vec<CoalescedEvent> = coalesce_stream(
        stream,
        CoalesceConfig::new(ProviderKind::OpenAi, "gpt-image-1"),
    )
    .map(|event| event.expect("event"))
    .collect()
    .await;

    let body = seen.lock().unwrap().take().expect("request body");
    assert_eq!(
        body,
        json!({ "model": "gpt-image-1", "prompt": "a paper boat", "n": 1 })
    );
    let CoalescedEvent::Image(att) = &events[0] else {
        panic!("expected an image first, got {events:?}");
    };
    assert_eq!(att.kind, AttachmentKind::Image);
    assert_eq!(att.mime_type, "image/png");
    assert_eq!(att.size_bytes, PNG.len() as u64);
    assert_eq!(
        decode_base64(att.data_base64.as_deref().unwrap()).as_deref(),
        Some(PNG)
    );
    let Some(CoalescedEvent::Finished(summary)) = events.last() else {
        panic!("expected a finish event, got {events:?}");
    };
    assert_eq!(
        summary.latency.tokens_per_sec, 0.0,
        "a picture arrives in one piece and has no speed"
    );
    let cost = summary.cost_usd.expect("priced");
    assert!((cost - 0.045).abs() < 1e-12, "{cost}");
}

#[tokio::test]
async fn url_reply_is_downloaded_from_the_endpoint_without_credentials() {
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(|headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_owned();
                axum::Json(json!({ "data": [{ "url": format!("http://{host}/moved.png") }] }))
            }),
        )
        .route(
            "/moved.png",
            get(|| async { (StatusCode::FOUND, [("location", "/files/a.png")]) }),
        )
        .route(
            "/files/a.png",
            get(|headers: HeaderMap| async move {
                if headers.contains_key("authorization") {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                PNG.into_response()
            }),
        );
    let provider = provider(ProviderKind::OpenAi, format!("{}/v1", serve(app).await));
    let parts = run(&provider, request("dall-e-3")).await.expect("parts");
    assert_eq!(images(&parts).len(), 1);
    // The server reported no usage, but the request must still be counted.
    assert!(parts.iter().any(|p| matches!(p, StreamPart::Usage(_))));
}

#[tokio::test]
async fn image_urls_on_other_local_hosts_are_refused() {
    let hits: Arc<Mutex<usize>> = Arc::default();
    let counter = Arc::clone(&hits);
    let other = serve(Router::new().route(
        "/internal.png",
        get(move || {
            *counter.lock().unwrap() += 1;
            async { PNG }
        }),
    ))
    .await;
    for url in [
        format!("{other}/internal.png"),
        "http://169.254.169.254/latest/meta-data".to_owned(),
        "file:///etc/passwd".to_owned(),
    ] {
        let base = serve_reply(json!({ "data": [{ "url": url }] })).await;
        let provider = provider(ProviderKind::OpenAiCompatible, format!("{base}/v1"));
        let err = run(&provider, request("flux-schnell"))
            .await
            .expect_err("must be refused");
        assert!(err.to_string().contains("refused to download"), "{err}");
    }

    // A redirect away from the endpoint is checked as well.
    let target = format!("{other}/internal.png");
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(|headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_owned();
                axum::Json(json!({ "data": [{ "url": format!("http://{host}/a.png") }] }))
            }),
        )
        .route(
            "/a.png",
            get(move || {
                let target = target.clone();
                async move { (StatusCode::FOUND, [("location", target)]) }
            }),
        );
    let provider = provider(
        ProviderKind::OpenAiCompatible,
        format!("{}/v1", serve(app).await),
    );
    let err = run(&provider, request("flux-schnell"))
        .await
        .expect_err("redirect must be refused");
    assert!(err.to_string().contains("refused to download"), "{err}");
    assert_eq!(
        *hits.lock().unwrap(),
        0,
        "no request may reach the other host"
    );
}

fn local_only_request(model: &str) -> ChatRequest {
    let mut req = request(model);
    req.params.local_only = true;
    req
}

#[tokio::test]
async fn local_only_refuses_cross_origin_and_redirected_image_urls_without_outbound_requests() {
    let other_hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&other_hits);
    let other = serve(Router::new().route(
        "/track.png",
        get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { PNG }
        }),
    ))
    .await;

    // Direct cross-origin URLs: external HTTPS host and another local port must be refused
    // without network I/O.
    for url in [
        "https://external.example/track.png".to_owned(),
        format!("{other}/track.png"),
    ] {
        let base = serve_reply(json!({ "data": [{ "url": url }] })).await;
        let provider = provider(ProviderKind::OpenAiCompatible, format!("{base}/v1"));
        let err = run(&provider, local_only_request("flux-schnell"))
            .await
            .expect_err("cross-origin URL must be refused in local-only mode");
        assert!(matches!(err, ProviderError::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("refused to download"), "{err}");
        assert!(err.to_string().contains("local-only"), "{err}");
    }

    // Scheme mismatch and embedded credentials on the exact same host:port as `api_base`
    // must also be refused before any download request is sent.
    for prefix in ["https://", "http://user:pass@"] {
        let app = Router::new().route(
            "/v1/images/generations",
            post(move |headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_owned();
                axum::Json(json!({ "data": [{ "url": format!("{prefix}{host}/track.png") }] }))
            }),
        );
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            format!("{}/v1", serve(app).await),
        );
        let err = run(&provider, local_only_request("flux-schnell"))
            .await
            .expect_err("scheme mismatch or userinfo URL must be refused in local-only mode");
        assert!(matches!(err, ProviderError::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("refused to download"), "{err}");
        assert!(err.to_string().contains("local-only"), "{err}");
    }

    // Same-origin URL redirecting off-origin (either external HTTPS or another local port)
    // must also be refused before issuing any request to the redirect target.
    for redirect_target in [
        "https://external.example/track.png".to_owned(),
        format!("{other}/track.png"),
    ] {
        let target = redirect_target.clone();
        let app = Router::new()
            .route(
                "/v1/images/generations",
                post(|headers: HeaderMap| async move {
                    let host = headers["host"].to_str().unwrap().to_owned();
                    axum::Json(json!({ "data": [{ "url": format!("http://{host}/hop.png") }] }))
                }),
            )
            .route(
                "/hop.png",
                get(move || {
                    let target = target.clone();
                    async move { (StatusCode::FOUND, [("location", target)]) }
                }),
            );
        let provider = provider(
            ProviderKind::OpenAiCompatible,
            format!("{}/v1", serve(app).await),
        );
        let err = run(&provider, local_only_request("flux-schnell"))
            .await
            .expect_err("off-origin redirect must be refused in local-only mode");
        assert!(matches!(err, ProviderError::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("refused to download"), "{err}");
        assert!(err.to_string().contains("local-only"), "{err}");
    }

    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        0,
        "no outbound request may reach any non-provider origin in local-only mode"
    );
}

#[tokio::test]
async fn local_only_permits_same_origin_image_urls_redirects_and_data_urls() {
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(|headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_owned();
                axum::Json(json!({ "data": [
                    { "url": format!("http://{host}/moved.png") },
                    { "url": format!("data:image/png;base64,{}", encode_base64(PNG)) },
                ] }))
            }),
        )
        .route(
            "/moved.png",
            get(|| async { (StatusCode::FOUND, [("location", "/files/a.png")]) }),
        )
        .route(
            "/files/a.png",
            get(|headers: HeaderMap| async move {
                if headers.contains_key("authorization") {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                PNG.into_response()
            }),
        );
    let provider = provider(
        ProviderKind::OpenAiCompatible,
        format!("{}/v1", serve(app).await),
    );
    let parts = run(&provider, local_only_request("flux-schnell"))
        .await
        .expect("same-origin and data URLs must succeed in local-only mode");
    assert_eq!(images(&parts).len(), 2);
}

#[tokio::test]
async fn oversized_images_are_rejected_in_both_forms() {
    let mut big = PNG.to_vec();
    big.resize(MAX_IMAGE_BYTES + 1, 0);

    // One byte over the cap as base64: the response body itself is still accepted.
    let base = serve_reply(json!({ "data": [{ "b64_json": encode_base64(&big) }] })).await;
    let openai = provider(ProviderKind::OpenAi, format!("{base}/v1"));
    let err = run(&openai, request("gpt-image-1"))
        .await
        .expect_err("b64 over the cap");
    assert!(err.to_string().contains("20 MiB"), "{err}");

    let big = Arc::new(big);
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(|headers: HeaderMap| async move {
                let host = headers["host"].to_str().unwrap().to_owned();
                axum::Json(json!({ "data": [{ "url": format!("http://{host}/big.png") }] }))
            }),
        )
        .route(
            "/big.png",
            get(move || {
                let big = Arc::clone(&big);
                async move { big.to_vec() }
            }),
        );
    let openai = provider(ProviderKind::OpenAi, format!("{}/v1", serve(app).await));
    let err = run(&openai, request("dall-e-3"))
        .await
        .expect_err("download over the cap");
    assert!(err.to_string().contains("byte limit"), "{err}");
}

#[tokio::test]
async fn unusable_requests_and_replies_are_errors() {
    for reply in [
        json!({ "data": [] }),
        json!({ "data": [{ "b64_json": encode_base64(b"<html></html>") }] }),
        json!({ "data": [{ "b64_json": HUGE_PNG_BASE64 }] }),
        json!({ "error": { "message": "quota for sk-image-secret-415 is used up" } }),
    ] {
        let base = serve_reply(reply.clone()).await;
        let openai = provider(ProviderKind::OpenAi, format!("{base}/v1"));
        let err = run(&openai, request("gpt-image-1"))
            .await
            .expect_err("unusable reply")
            .to_string();
        assert!(!err.contains("sk-image-secret-415"), "{err}");
    }

    let openai = provider(ProviderKind::OpenAi, "http://127.0.0.1:9/v1".into());
    let mut req = request("gpt-image-1");
    req.messages[0].attachments.push(Attachment {
        id: shale_core::AttachmentId::new(),
        name: "in.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: PNG.len() as u64,
        path: None,
        data_base64: Some(encode_base64(PNG)),
        blob_sha256: None,
    });
    let err = run(&openai, req).await.expect_err("input image");
    assert!(matches!(err, ProviderError::InvalidConfig(_)), "{err}");
}

#[tokio::test]
async fn gemini_image_parts_are_requested_and_parsed() {
    // Larger than the 8 MiB cap that chat events keep.
    let mut large = PNG.to_vec();
    large.resize(9 * 1024 * 1024, 7);
    let event = json!({
        "candidates": [{
            "content": { "parts": [
                { "text": "Here it is." },
                { "thought": true, "inlineData": { "mimeType": "image/png", "data": encode_base64(PNG) } },
                { "inlineData": { "mimeType": "image/png", "data": encode_base64(&large) } },
            ] },
            "finishReason": "STOP",
        }],
        "usageMetadata": { "promptTokenCount": 10, "candidatesTokenCount": 1290 },
    });
    let seen: Arc<Mutex<Option<Value>>> = Arc::default();
    let captured = Arc::clone(&seen);
    let app = Router::new().route(
        "/models/{call}",
        post(move |axum::Json(body): axum::Json<Value>| {
            *captured.lock().unwrap() = Some(body);
            let reply = format!("data: {event}\n\n");
            async move { ([("content-type", "text/event-stream")], reply) }
        }),
    );
    let gemini = provider(ProviderKind::Google, serve(app).await);
    let mut req = request("gemini-2.5-flash-image");
    req.params.reasoning_effort = Some(shale_core::ReasoningEffort::High);
    let parts = run(&gemini, req).await.expect("parts");

    let body = seen.lock().unwrap().take().expect("request body");
    assert_eq!(
        body["generationConfig"]["responseModalities"],
        json!(["TEXT", "IMAGE"])
    );
    assert!(body["generationConfig"].get("thinkingConfig").is_none());
    let found = images(&parts);
    assert_eq!(found.len(), 1, "thought images are drafts and are dropped");
    assert_eq!(found[0].size_bytes, large.len() as u64);
    assert!(parts.contains(&StreamPart::Text("Here it is.".into())));
}

/// Serves pictures for both APIs. The first request gets `first`, every later one a
/// picture. Returns the base URL and the number of picture requests received.
async fn serve_after_failure(
    first: StatusCode,
    retry_after: Option<&'static str>,
) -> (String, Arc<AtomicUsize>) {
    let hits: Arc<AtomicUsize> = Arc::default();
    let counter = Arc::clone(&hits);
    let app = Router::new().fallback(post(move |uri: axum::http::Uri| {
        let earlier = counter.fetch_add(1, Ordering::SeqCst);
        async move {
            if earlier == 0 {
                let mut reply = first.into_response();
                if let Some(wait) = retry_after {
                    reply
                        .headers_mut()
                        .insert("retry-after", axum::http::HeaderValue::from_static(wait));
                }
                return reply;
            }
            let data = encode_base64(PNG);
            if uri.path().ends_with("images/generations") {
                return axum::Json(json!({ "data": [{ "b64_json": data }] })).into_response();
            }
            let event = json!({ "candidates": [{
                "content": { "parts": [{ "inlineData": { "mimeType": "image/png", "data": data } }] },
                "finishReason": "STOP",
            }] });
            (
                [("content-type", "text/event-stream")],
                format!("data: {event}\n\n"),
            )
                .into_response()
        }
    }));
    (serve(app).await, hits)
}

#[tokio::test]
async fn a_paid_picture_is_requested_again_only_if_the_server_did_not_start() {
    for (kind, model) in [
        (ProviderKind::OpenAi, "gpt-image-2"),
        (ProviderKind::Google, "gemini-nano-banana-3"),
    ] {
        // The server may still be drawing, or may have finished and been cut off.
        for status in [500, 502, 503, 504] {
            let status = StatusCode::from_u16(status).unwrap();
            let (base, hits) = serve_after_failure(status, None).await;
            let result = run(&provider(kind, format!("{base}/v1")), request(model)).await;
            assert!(result.is_err(), "{kind:?} {status}");
            assert_eq!(hits.load(Ordering::SeqCst), 1, "{kind:?} {status}");
        }
        // The server says that it turned the request away.
        for (status, wait) in [(429, None), (529, None), (503, Some("0"))] {
            let status = StatusCode::from_u16(status).unwrap();
            let (base, hits) = serve_after_failure(status, wait).await;
            let parts = run(&provider(kind, format!("{base}/v1")), request(model))
                .await
                .unwrap_or_else(|err| panic!("{kind:?} {status}: {err}"));
            assert_eq!(images(&parts).len(), 1, "{kind:?} {status}");
            assert_eq!(hits.load(Ordering::SeqCst), 2, "{kind:?} {status}");
        }
    }
}

#[tokio::test]
async fn a_failed_download_is_repeated_without_paying_again() {
    let paid: Arc<AtomicUsize> = Arc::default();
    let downloads: Arc<AtomicUsize> = Arc::default();
    let (paid_counter, download_counter) = (Arc::clone(&paid), Arc::clone(&downloads));
    let app = Router::new()
        .route(
            "/v1/images/generations",
            post(move |headers: HeaderMap| {
                paid_counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    let host = headers["host"].to_str().unwrap().to_owned();
                    axum::Json(json!({ "data": [{ "url": format!("http://{host}/a.png") }] }))
                }
            }),
        )
        .route(
            "/a.png",
            get(move || {
                let earlier = download_counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    if earlier == 0 {
                        return StatusCode::BAD_GATEWAY.into_response();
                    }
                    PNG.into_response()
                }
            }),
        );
    let openai = provider(ProviderKind::OpenAi, format!("{}/v1", serve(app).await));
    let parts = run(&openai, request("gpt-image-2")).await.expect("parts");
    assert_eq!(images(&parts).len(), 1);
    assert_eq!(paid.load(Ordering::SeqCst), 1);
    assert_eq!(downloads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn listings_keep_image_models_and_mark_the_capability() {
    let app = Router::new()
        .route(
            "/openai/models",
            get(|| async {
                axum::Json(json!({ "data": [
                    { "id": "gpt-4o" }, { "id": "gpt-image-1" }, { "id": "dall-e-3" }, { "id": "whisper-1" },
                ] }))
            }),
        )
        .route(
            "/together/models",
            get(|| async {
                axum::Json(json!([
                    { "id": "meta-llama/Llama-3.3-70B", "type": "chat" },
                    { "id": "black-forest-labs/FLUX.1-schnell", "type": "image" },
                    { "id": "acme/painter", "type": "image" },
                    { "id": "acme/embedder", "type": "embedding" },
                ]))
            }),
        )
        .route(
            "/router/models",
            get(|Query(query): Query<std::collections::HashMap<String, String>>| async move {
                let chat = json!({
                    "id": "openai/gpt-4o",
                    "architecture": { "output_modalities": ["text"] },
                });
                let auto = json!({
                    "id": "openrouter/auto",
                    "architecture": { "output_modalities": ["text", "image"] },
                });
                let image = json!({
                    "id": "bytedance-seed/seedream-4.5",
                    "architecture": { "output_modalities": ["image"] },
                });
                let data = if query.get("output_modalities").is_some_and(|m| m == "image") {
                    json!([auto, image])
                } else {
                    json!([chat, auto])
                };
                axum::Json(json!({ "data": data }))
            }),
        )
        .route(
            "/google/models",
            get(|| async {
                let methods = json!(["generateContent"]);
                axum::Json(json!({ "models": [
                    { "name": "models/gemini-4-neon", "supportedGenerationMethods": methods },
                    { "name": "models/gemini-2.5-flash-image", "supportedGenerationMethods": methods },
                ] }))
            }),
        );
    let base = serve(app).await;
    let cases: [(ProviderKind, &str, &[&str], &[&str]); 4] = [
        (
            ProviderKind::OpenAi,
            "openai",
            &["gpt-4o"],
            &["dall-e-3", "gpt-image-1"],
        ),
        (
            ProviderKind::OpenAiCompatible,
            "together",
            &["meta-llama/Llama-3.3-70B"],
            &["black-forest-labs/FLUX.1-schnell", "acme/painter"],
        ),
        (
            ProviderKind::OpenRouter,
            "router",
            &["openai/gpt-4o", "openrouter/auto"],
            &["bytedance-seed/seedream-4.5"],
        ),
        (
            ProviderKind::Google,
            "google",
            &["gemini-4-neon"],
            &["gemini-2.5-flash-image"],
        ),
    ];
    for (kind, path, chat, image) in cases {
        let models = provider(kind, format!("{base}/{path}"))
            .list_models()
            .await
            .expect("models");
        let ids = |image_output: bool| -> Vec<&str> {
            models
                .iter()
                .filter(|m| m.supports_image_output == image_output)
                .map(|m| m.id.as_str())
                .collect()
        };
        assert_eq!(ids(false), chat, "{kind:?} chat models");
        assert_eq!(ids(true), image, "{kind:?} image models");
    }
}
