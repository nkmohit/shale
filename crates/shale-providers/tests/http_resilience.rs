//! Regression tests for HTTP transport resilience, cancellation, transient
//! retry backoff, strict JSON body reading, and SSE EOF error propagation.
//!
//! Every test runs against a local loopback server (`127.0.0.1:0`) with zero
//! external network access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use bytes::Bytes;
use futures::StreamExt;
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};
use shale_core::tree::Message;
use shale_providers::{
    ChatRequest, MAX_EVENT_BYTES, ProviderError, SseParser, StreamPart, build_provider,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

async fn spawn_mock(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn provider_cfg(base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = base_url;
    cfg
}

fn sample_chat_req() -> ChatRequest {
    ChatRequest::new(
        "gpt-4o",
        vec![Message::user(ConversationId::new(), None, "ping")],
        ModelParams::default(),
    )
}

fn ok_sse_response(text: &str) -> Response {
    let payload = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    let stream = futures::stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(payload))]);
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

async fn drain_text(mut stream: shale_providers::PartStream) -> Result<String, ProviderError> {
    let mut out = String::new();
    while let Some(item) = stream.next().await {
        match item? {
            StreamPart::Text(t) => out.push_str(&t),
            StreamPart::Finish(_) => break,
            _ => {}
        }
    }
    Ok(out)
}

#[tokio::test]
async fn stalled_502_error_body_aborts_promptly_on_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");

    let srv = tokio::spawn(async move {
        // Accept any connection, send HTTP 502 with an incomplete body, and stall forever.
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2048];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 4096\r\n\r\n{\"error\":\"stalled",
                    )
                    .await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_secs(60)).await;
            });
        }
    });

    let provider = build_provider(
        &provider_cfg(format!("http://{addr}/v1")),
        Some(SecretKey::new("sk-test-cancel-502")),
    )
    .expect("build provider");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let t0 = Instant::now();
    let res = provider.stream_chat(sample_chat_req(), cancel).await;
    let elapsed = t0.elapsed();
    let err = match res {
        Ok(_) => panic!("stalled 502 must fail with Cancelled"),
        Err(e) => e,
    };

    assert_eq!(err, ProviderError::Cancelled);
    assert!(
        elapsed < Duration::from_millis(500),
        "cancellation took too long: {elapsed:?}"
    );

    srv.abort();
}

#[tokio::test]
async fn stalled_non_retryable_error_body_aborts_promptly_on_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");

    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 4096\r\n\r\n{\"error\":\"stalled",
                )
                .await;
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });

    let provider = build_provider(
        &provider_cfg(format!("http://{addr}/v1")),
        Some(SecretKey::new("sk-test-cancel-400")),
    )
    .expect("build provider");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let t0 = Instant::now();
    let res = provider.stream_chat(sample_chat_req(), cancel).await;
    let elapsed = t0.elapsed();
    let err = match res {
        Ok(_) => panic!("stalled 400 must fail with Cancelled"),
        Err(e) => e,
    };

    assert_eq!(err, ProviderError::Cancelled);
    assert!(
        elapsed < Duration::from_millis(500),
        "cancellation of stalled error body took too long: {elapsed:?}"
    );

    srv.abort();
}

#[tokio::test]
async fn retries_headerless_transient_statuses_with_backoff_then_succeeds() {
    for status_code in [429u16, 500, 502, 503, 504, 529] {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let status = StatusCode::from_u16(status_code).expect("valid status");

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let hits = Arc::clone(&hits_srv);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        Response::builder()
                            .status(status)
                            .body(Body::from(r#"{"error":{"message":"transient failure"}}"#))
                            .expect("error response")
                    } else {
                        ok_sse_response("recovered")
                    }
                }
            }),
        );

        let base = spawn_mock(app).await;
        let provider = build_provider(
            &provider_cfg(format!("{base}/v1")),
            Some(SecretKey::new("sk-test-retry")),
        )
        .expect("build provider");

        let stream = provider
            .stream_chat(sample_chat_req(), CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("status {status_code} should retry and succeed, got {e:?}"));
        let text = drain_text(stream).await.expect("drain stream");
        assert_eq!(text, "recovered", "status={status_code}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "expected 2 failed attempts + 1 success for status {status_code}"
        );
    }
}

#[tokio::test]
async fn cancel_mid_backoff_aborts_immediately() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let hits = Arc::clone(&hits_srv);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .body(Body::from(r#"{"error":{"message":"slow down"}}"#))
                    .expect("429 response")
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-test-cancel-backoff")),
    )
    .expect("build provider");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });

    let t0 = Instant::now();
    let res = provider.stream_chat(sample_chat_req(), cancel).await;
    let elapsed = t0.elapsed();
    let err = match res {
        Ok(_) => panic!("must fail with Cancelled"),
        Err(e) => e,
    };

    assert_eq!(err, ProviderError::Cancelled);
    assert!(
        elapsed < Duration::from_millis(500),
        "mid-backoff cancel took too long: {elapsed:?}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "must not issue retry attempt after cancellation"
    );
}

#[tokio::test]
async fn retries_honor_retry_after_ms_http_date_and_clamp_huge_retry_after() {
    // 1. retry-after-ms retries quickly and succeeds.
    let ms_hits = Arc::new(AtomicUsize::new(0));
    let ms_hits_srv = Arc::clone(&ms_hits);

    // 2. Huge Retry-After float (1e300) clamps cleanly and surfaces RateLimit immediately without retrying.
    let huge_hits = Arc::new(AtomicUsize::new(0));
    let huge_hits_srv = Arc::clone(&huge_hits);

    // 3. Past RFC 9110 HTTP-date Retry-After retries after the default backoff and succeeds.
    let date_hits = Arc::new(AtomicUsize::new(0));
    let date_hits_srv = Arc::clone(&date_hits);

    let app = Router::new()
        .route(
            "/ms/chat/completions",
            post(move || {
                let hits = Arc::clone(&ms_hits_srv);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) < 2 {
                        Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header("retry-after-ms", "30")
                            .body(Body::from(r#"{"error":{"message":"rate limited"}}"#))
                            .expect("429")
                    } else {
                        ok_sse_response("ms-ok")
                    }
                }
            }),
        )
        .route(
            "/huge/chat/completions",
            post(move || {
                let hits = Arc::clone(&huge_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header("retry-after", "1e300")
                        .body(Body::from(r#"{"error":{"message":"quota exhausted"}}"#))
                        .expect("429")
                }
            }),
        )
        .route(
            "/date/chat/completions",
            post(move || {
                let hits = Arc::clone(&date_hits_srv);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")
                            .body(Body::from(r#"{"error":{"message":"retry now"}}"#))
                            .expect("429")
                    } else {
                        ok_sse_response("date-ok")
                    }
                }
            }),
        );

    let base = spawn_mock(app).await;

    let ms_provider = build_provider(
        &provider_cfg(format!("{base}/ms")),
        Some(SecretKey::new("sk-test-ms")),
    )
    .expect("build provider");
    let t0 = Instant::now();
    let stream = ms_provider
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
        .expect("retry-after-ms succeeds");
    assert_eq!(drain_text(stream).await.expect("text"), "ms-ok");
    assert_eq!(ms_hits.load(Ordering::SeqCst), 3);
    assert!(t0.elapsed() < Duration::from_secs(2));

    let huge_provider = build_provider(
        &provider_cfg(format!("{base}/huge")),
        Some(SecretKey::new("sk-test-huge")),
    )
    .expect("build provider");
    let err = match huge_provider
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("huge Retry-After must surface RateLimit without auto-retrying"),
        Err(e) => e,
    };
    assert!(
        matches!(
            err,
            ProviderError::RateLimit {
                retry_after_secs: Some(86_400),
                ..
            }
        ),
        "expected clamped 86400s RateLimit, got {err:?}"
    );
    assert_eq!(huge_hits.load(Ordering::SeqCst), 1);

    let date_provider = build_provider(
        &provider_cfg(format!("{base}/date")),
        Some(SecretKey::new("sk-test-date")),
    )
    .expect("build provider");
    let stream = date_provider
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
        .expect("past HTTP-date retry succeeds");
    assert_eq!(drain_text(stream).await.expect("text"), "date-ok");
    assert_eq!(date_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn permanent_transient_error_stops_after_bounded_retries_and_4xx_never_retries() {
    let srv_503_hits = Arc::new(AtomicUsize::new(0));
    let srv_503_hits_c = Arc::clone(&srv_503_hits);
    let srv_401_hits = Arc::new(AtomicUsize::new(0));
    let srv_401_hits_c = Arc::clone(&srv_401_hits);

    let app = Router::new()
        .route(
            "/err503/chat/completions",
            post(move || {
                let hits = Arc::clone(&srv_503_hits_c);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .header("retry-after", "0")
                        .body(Body::from(r#"{"error":{"message":"down"}}"#))
                        .expect("503")
                }
            }),
        )
        .route(
            "/err401/chat/completions",
            post(move || {
                let hits = Arc::clone(&srv_401_hits_c);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(StatusCode::UNAUTHORIZED)
                        .body(Body::from(r#"{"error":{"message":"invalid key"}}"#))
                        .expect("401")
                }
            }),
        );

    let base = spawn_mock(app).await;

    let p503 = build_provider(
        &provider_cfg(format!("{base}/err503")),
        Some(SecretKey::new("sk-test-503")),
    )
    .expect("build");
    let err = match p503
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("permanent 503 must fail"),
        Err(e) => e,
    };
    assert!(
        matches!(err, ProviderError::Http { status: 503, .. }),
        "got {err:?}"
    );
    // 1 initial attempt + 3 retries = 4 total requests.
    assert_eq!(srv_503_hits.load(Ordering::SeqCst), 4);

    let p401 = build_provider(
        &provider_cfg(format!("{base}/err401")),
        Some(SecretKey::new("sk-test-401")),
    )
    .expect("build");
    let err = match p401
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("401 must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, ProviderError::Auth { .. }), "got {err:?}");
    assert_eq!(srv_401_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn mid_body_tcp_abort_in_get_json_maps_to_network_and_health_check_false() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");

    let srv = tokio::spawn(async move {
        // Serve two truncated responses (one for list_models, one for health_check).
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1000\r\n\r\n{\"data\":[{\"id\":\"gpt-4o\"",
                )
                .await;
            let _ = sock.flush().await;
            drop(sock);
        }
    });

    let provider = build_provider(
        &provider_cfg(format!("http://{addr}/v1")),
        Some(SecretKey::new("sk-test-abort")),
    )
    .expect("build provider");

    let list_err = provider
        .list_models()
        .await
        .expect_err("truncated TCP body must fail");
    assert!(
        matches!(list_err, ProviderError::Network(_)),
        "expected ProviderError::Network for mid-body disconnect, got {list_err:?}"
    );

    let healthy = provider
        .health_check()
        .await
        .expect("health_check must treat mid-body disconnect as offline Ok(false)");
    assert!(!healthy, "expected health_check Ok(false)");

    srv.abort();
}

#[tokio::test]
async fn oversized_json_metadata_response_returns_protocol_size_limit_error() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");

    let srv = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            // Advertise 20 MiB (> 16 MiB MAX_JSON_BODY_BYTES).
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20971520\r\n\r\n{}",
                )
                .await;
            let _ = sock.flush().await;
        }
    });

    let provider = build_provider(
        &provider_cfg(format!("http://{addr}/v1")),
        Some(SecretKey::new("sk-test-oversized")),
    )
    .expect("build provider");

    let err = provider
        .list_models()
        .await
        .expect_err("oversized JSON response must fail");
    assert!(
        matches!(err, ProviderError::Protocol(ref m) if m.contains("byte limit")),
        "expected Protocol size-limit error, got {err:?}"
    );

    srv.abort();
}

#[test]
fn sse_parser_finish_propagates_max_event_bytes_error() {
    let mut parser = SseParser::new();
    let mut first_line = Vec::with_capacity(MAX_EVENT_BYTES + 8);
    first_line.extend_from_slice(b"data: ");
    first_line.resize(first_line.len() + MAX_EVENT_BYTES - 10, b'x');
    first_line.push(b'\n');

    assert!(
        parser
            .push(&first_line)
            .expect("under limit line must succeed")
            .is_empty()
    );
    // Unterminated final data line at EOF pushes accumulated event over MAX_EVENT_BYTES.
    assert!(
        parser
            .push(b"data: overflow-at-eof")
            .expect("buffering unterminated line under MAX_LINE_BYTES succeeds")
            .is_empty()
    );

    let err = parser
        .finish()
        .expect_err("finish must propagate MAX_EVENT_BYTES protocol error");
    assert!(
        matches!(err, ProviderError::Protocol(ref m) if m.contains("SSE event data exceeds")),
        "expected Protocol size-limit error, got {err:?}"
    );
}

#[tokio::test]
async fn stream_chat_propagates_sse_eof_max_event_bytes_error() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let mut first = Vec::with_capacity(MAX_EVENT_BYTES + 8);
            first.extend_from_slice(b"data: ");
            first.resize(first.len() + MAX_EVENT_BYTES - 10, b'a');
            first.push(b'\n');

            let tail = Bytes::from_static(b"data: overflow-without-trailing-newline");
            let stream = futures::stream::iter(vec![
                Ok::<Bytes, std::io::Error>(Bytes::from(first)),
                Ok::<Bytes, std::io::Error>(tail),
            ]);
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .expect("sse response")
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-test-sse-eof")),
    )
    .expect("build provider");

    let mut stream = provider
        .stream_chat(sample_chat_req(), CancellationToken::new())
        .await
        .expect("stream starts");
    let err = stream
        .next()
        .await
        .expect("stream must yield EOF protocol error")
        .expect_err("EOF overflow must be Err");
    assert!(
        matches!(err, ProviderError::Protocol(ref m) if m.contains("SSE event data exceeds")),
        "expected Protocol SSE size-limit error, got {err:?}"
    );
}

/// Accepts connections and reads requests, but never writes a byte back.
/// Counts connections so tests can prove that an expired deadline is not retried.
async fn spawn_silent_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                while matches!(sock.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    (format!("http://{addr}"), accepted)
}

#[tokio::test]
async fn server_that_never_sends_headers_fails_at_the_header_deadline() {
    for kind in [
        ProviderKind::OpenAi,
        ProviderKind::LmStudio,
        ProviderKind::Anthropic,
        ProviderKind::Google,
    ] {
        let (base_url, accepted) = spawn_silent_server().await;
        let mut cfg = ProviderConfig::for_kind(kind);
        cfg.base_url = base_url;
        let provider =
            build_provider(&cfg, Some(SecretKey::new("sk-test-silent"))).expect("build provider");
        let req = sample_chat_req().with_response_header_timeout(Duration::from_secs(1));

        let result = tokio::time::timeout(
            Duration::from_secs(20),
            provider.stream_chat(req, CancellationToken::new()),
        )
        .await
        .unwrap_or_else(|_| panic!("{kind:?}: request ignored its header deadline"));

        let Err(ProviderError::Network(message)) = result else {
            panic!("{kind:?}: a silent server must fail with a network error");
        };
        assert!(
            message.contains("no response headers within 1s"),
            "{kind:?}: {message}"
        );
        assert!(
            message.contains("\"Wait for a model server to respond\" in Settings → General"),
            "{kind:?}: the error must say where to raise the limit: {message}"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 1, "{kind:?}: retried");
    }
}

#[tokio::test]
async fn cancel_while_waiting_for_headers_wins_over_the_deadline() {
    let (base_url, _accepted) = spawn_silent_server().await;
    let provider = build_provider(
        &provider_cfg(base_url),
        Some(SecretKey::new("sk-test-silent")),
    )
    .expect("build provider");
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });

    let result = tokio::time::timeout(
        Duration::from_secs(20),
        provider.stream_chat(sample_chat_req(), cancel),
    )
    .await
    .expect("cancel must end the wait for headers");
    assert!(matches!(result, Err(ProviderError::Cancelled)));
}

#[tokio::test]
async fn header_deadline_does_not_limit_the_response_body() {
    // Headers arrive at once; the body takes longer than the header deadline.
    let app = Router::new().route(
        "/chat/completions",
        post(|| async {
            let body = futures::stream::once(async {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"choices\":[{\"delta\":{\"content\":\"slow\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                ))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(body))
                .expect("sse response")
        }),
    );
    let provider = build_provider(
        &provider_cfg(spawn_mock(app).await),
        Some(SecretKey::new("sk-test-slow-body")),
    )
    .expect("build provider");

    let stream = provider
        .stream_chat(
            sample_chat_req().with_response_header_timeout(Duration::from_secs(1)),
            CancellationToken::new(),
        )
        .await
        .expect("headers arrive before the deadline");
    assert_eq!(drain_text(stream).await.expect("stream text"), "slow");
}
