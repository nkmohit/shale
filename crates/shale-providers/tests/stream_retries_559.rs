//! Regression tests for retrying errors that the server reports inside a `200`
//! response and connections dropped before a response (#559), explaining `200` responses that are not event
//! streams (#560), and honouring Google's `RetryInfo` delay (#705).
//!
//! Every test runs against a scripted loopback server with no external network
//! access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};
use shale_core::tree::Message;
use shale_providers::{
    ChatRequest, FinishReason, LlmProvider, OpenAiProvider, ProviderError, StreamPart,
    build_provider,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const SSE: &str = "text/event-stream";

/// What the mock server does with one request.
#[derive(Clone)]
enum Reply {
    /// A complete response, then close.
    Body {
        status: u16,
        headers: String,
        body: String,
    },
    /// Close without answering.
    Drop,
    /// Accept the request and never answer.
    Silent,
    /// Send part of a chunked `200` event stream, then close mid-body.
    Cut(String),
    /// Send part of a chunked `200` event stream, then go silent.
    Stall(String),
}

fn sse(body: &str) -> Reply {
    ok(SSE, body)
}

fn ok(content_type: &str, body: &str) -> Reply {
    status(200, &format!("content-type: {content_type}\r\n"), body)
}

fn status(status: u16, headers: &str, body: &str) -> Reply {
    Reply::Body {
        status,
        headers: headers.to_owned(),
        body: body.to_owned(),
    }
}

/// Reads one whole request so that closing the socket sends a clean FIN.
async fn read_request(sock: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let len: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0);
        if buf.len() >= end + 4 + len {
            return;
        }
    }
}

/// Serves `script` one reply per connection, repeating the last, and counts requests.
async fn serve(script: Vec<Reply>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}/v1", listener.local_addr().expect("addr"));
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let hit = counter.fetch_add(1, Ordering::SeqCst);
            let reply = script[hit.min(script.len() - 1)].clone();
            tokio::spawn(async move {
                read_request(&mut sock).await;
                match reply {
                    Reply::Body {
                        status,
                        headers,
                        body,
                    } => {
                        let head = format!(
                            "HTTP/1.1 {status} Mock\r\n{headers}content-length: {}\r\n\
                             connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(body.as_bytes()).await;
                    }
                    Reply::Drop => {}
                    Reply::Silent => tokio::time::sleep(Duration::from_secs(60)).await,
                    Reply::Cut(part) => write_partial(&mut sock, &part).await,
                    Reply::Stall(part) => {
                        write_partial(&mut sock, &part).await;
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                }
            });
        }
    });
    (base, hits)
}

async fn write_partial(sock: &mut TcpStream, part: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {SSE}\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{part}\r\n",
        part.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.flush().await;
}

fn config(kind: ProviderKind, base: &str) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base.to_owned();
    cfg
}

fn request() -> ChatRequest {
    ChatRequest::new(
        "test-model",
        vec![Message::user(ConversationId::new(), None, "ping")],
        ModelParams::default(),
    )
}

#[derive(Debug)]
struct Outcome {
    text: String,
    finish: Option<FinishReason>,
    error: Option<ProviderError>,
    requests: usize,
    elapsed: Duration,
}

impl Outcome {
    #[track_caller]
    fn assert_reply(&self, text: &str, requests: usize) {
        assert_eq!(self.error, None, "{self:?}");
        assert_eq!(self.text, text, "{self:?}");
        assert_eq!(self.finish, Some(FinishReason::Stop), "{self:?}");
        assert_eq!(self.requests, requests, "{self:?}");
    }

    #[track_caller]
    fn error(&self, requests: usize) -> &ProviderError {
        assert_eq!(self.requests, requests, "{self:?}");
        self.error.as_ref().expect("turn must fail")
    }
}

async fn run_with(
    provider: &dyn LlmProvider,
    hits: &AtomicUsize,
    cancel: CancellationToken,
) -> Outcome {
    run_request(provider, request(), hits, cancel).await
}

async fn run_request(
    provider: &dyn LlmProvider,
    request: ChatRequest,
    hits: &AtomicUsize,
    cancel: CancellationToken,
) -> Outcome {
    let started = Instant::now();
    let mut text = String::new();
    let mut finish = None;
    let mut error = None;
    match provider.stream_chat(request, cancel).await {
        Ok(mut stream) => {
            while let Some(item) = stream.next().await {
                match item {
                    Ok(StreamPart::Text(t)) => text.push_str(&t),
                    Ok(StreamPart::Finish(reason)) => finish = Some(reason),
                    Ok(_) => {}
                    Err(err) => error = Some(err),
                }
            }
        }
        Err(err) => error = Some(err),
    }
    Outcome {
        text,
        finish,
        error,
        requests: hits.load(Ordering::SeqCst),
        elapsed: started.elapsed(),
    }
}

async fn run(kind: ProviderKind, script: Vec<Reply>) -> Outcome {
    let (base, hits) = serve(script).await;
    let provider =
        build_provider(&config(kind, &base), Some(SecretKey::new("sk-test-559"))).expect("build");
    run_with(provider.as_ref(), &hits, CancellationToken::new()).await
}

const OPENAI_OK: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n\
     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
const OPENAI_ROLE: &str =
    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n";
const OPENAI_502: &str = "data: {\"error\":{\"code\":502,\"message\":\"upstream failed\"},\
     \"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n";
const ANTHROPIC_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\
     \"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";
const ANTHROPIC_OVERLOADED: &str = "event: error\ndata: {\"type\":\"error\",\
     \"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
const ANTHROPIC_OK: &str = "data: {\"type\":\"message_start\",\"message\":{}}\n\n\
     data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
     data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n\
     data: {\"type\":\"content_block_stop\",\"index\":0}\n\n\
     data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n\
     data: {\"type\":\"message_stop\"}\n\n";
const GEMINI_OK: &str = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]},\
     \"finishReason\":\"STOP\"}]}\n\n";

fn gemini_error(code: u16, delay: &str) -> String {
    format!(
        r#"{{"error":{{"code":{code},"message":"quota","details":[{{"@type":"type.googleapis.com/google.rpc.Help"}},{{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"{delay}"}}]}}}}"#
    )
}

// ---- #559: retries ---------------------------------------------------------

#[tokio::test]
async fn in_band_transient_error_before_output_is_retried() {
    let anthropic = [
        ANTHROPIC_OVERLOADED.to_owned(),
        format!("{ANTHROPIC_START}{ANTHROPIC_OVERLOADED}"),
    ];
    for failure in anthropic {
        run(
            ProviderKind::Anthropic,
            vec![sse(&failure), sse(ANTHROPIC_OK)],
        )
        .await
        .assert_reply("hello", 2);
    }
    // The error is still the server's own report without its final blank line.
    run(
        ProviderKind::Anthropic,
        vec![sse(ANTHROPIC_OVERLOADED.trim_end()), sse(ANTHROPIC_OK)],
    )
    .await
    .assert_reply("hello", 2);
    run(
        ProviderKind::OpenRouter,
        vec![
            sse("data: {\"error\":{\"code\":429,\"message\":\"slow down\"}}\n\n"),
            sse(OPENAI_OK),
        ],
    )
    .await
    .assert_reply("hello", 2);
    run(
        ProviderKind::OpenRouter,
        vec![
            sse(&format!(": PROCESSING\n\n{OPENAI_ROLE}{OPENAI_502}")),
            sse(OPENAI_OK),
        ],
    )
    .await
    .assert_reply("hello", 2);
    run(
        ProviderKind::Google,
        vec![
            sse("data: {\"error\":{\"code\":503,\"status\":\"UNAVAILABLE\",\"message\":\"busy\"}}\n\n"),
            sse(GEMINI_OK),
        ],
    )
    .await
    .assert_reply("hello", 2);
}

/// A base URL without a version falls back to the URL as typed after a 404. The
/// retry has to go to the form that answered.
#[tokio::test]
async fn stream_retry_uses_the_base_url_form_that_answered() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let app = axum::Router::new().route(
        "/messages",
        axum::routing::post(move || {
            let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                let body = if first {
                    ANTHROPIC_OVERLOADED
                } else {
                    ANTHROPIC_OK
                };
                ([("content-type", SSE)], body)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    let provider = build_provider(
        &config(ProviderKind::Anthropic, &base),
        Some(SecretKey::new("sk-test-559")),
    )
    .expect("build");
    run_with(provider.as_ref(), &hits, CancellationToken::new())
        .await
        .assert_reply("hello", 2);
}

#[tokio::test]
async fn failure_after_any_output_is_never_retried() {
    let openai = [
        // Visible text.
        r#"{"choices":[{"delta":{"content":"par"}}]}"#,
        // A tool call the decoder is still buffering.
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"f","arguments":"{"}}]}}]}"#,
        // An inline tag held back by the think splitter.
        r#"{"choices":[{"delta":{"content":"<thi"}}]}"#,
        // Output that Shale does not display.
        r#"{"choices":[{"delta":{"reasoning_details":[{"data":"abc"}]}}]}"#,
        // Billed output tokens with no content.
        r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":7}}"#,
    ];
    for chunk in openai {
        let out = run(
            ProviderKind::OpenRouter,
            vec![
                sse(&format!("data: {chunk}\n\n{OPENAI_502}")),
                sse(OPENAI_OK),
            ],
        )
        .await;
        assert!(
            matches!(out.error(1), ProviderError::Http { status: 502, .. }),
            "{chunk}: {out:?}"
        );
        assert!(!out.text.contains("hello"), "{out:?}");
    }

    for block in [
        r#"{"type":"text","text":"par"}"#,
        r#"{"type":"tool_use","id":"t","name":"f","input":{}}"#,
        r#"{"type":"redacted_thinking","data":"abc"}"#,
    ] {
        let start = format!(
            "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{block}}}\n\n"
        );
        let out = run(
            ProviderKind::Anthropic,
            vec![
                sse(&format!("{ANTHROPIC_START}{start}{ANTHROPIC_OVERLOADED}")),
                sse(ANTHROPIC_OK),
            ],
        )
        .await;
        assert!(
            matches!(out.error(1), ProviderError::Overloaded { status: None, .. }),
            "{block}: {out:?}"
        );
    }

    for chunk in [
        r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]}}]}"#,
        r#"{"usageMetadata":{"promptTokenCount":3,"thoughtsTokenCount":9}}"#,
    ] {
        let out = run(
            ProviderKind::Google,
            vec![
                sse(&format!(
                    "data: {chunk}\n\ndata: {{\"error\":{{\"code\":503,\"message\":\"busy\"}}}}\n\n"
                )),
                sse(GEMINI_OK),
            ],
        )
        .await;
        assert!(
            matches!(out.error(1), ProviderError::Http { status: 503, .. }),
            "{chunk}: {out:?}"
        );
    }
}

/// Some models omit the opening think tag, so the start of their reply is held
/// back. It is delivered on failure, and must rule out a retry.
#[tokio::test]
async fn failure_while_text_is_held_back_delivers_it_and_is_not_retried() {
    let held = r#"{"choices":[{"delta":{"content":"partial thought"}}]}"#;
    for failure in [
        sse(&format!("data: {held}\n\n{OPENAI_502}")),
        Reply::Cut(format!("data: {held}\n\n")),
    ] {
        let (base, hits) = serve(vec![failure, sse(OPENAI_OK)]).await;
        let provider = build_provider(
            &config(ProviderKind::OpenAiCompatible, &base),
            Some(SecretKey::new("sk-test-559")),
        )
        .expect("build");
        let mut request = request();
        request.model = "deepseek-r1:8b".into();
        let out = run_request(provider.as_ref(), request, &hits, CancellationToken::new()).await;
        assert!(out.error(1).is_transient(), "{out:?}");
        assert_eq!(out.text, "partial thought", "{out:?}");
    }
}

#[tokio::test]
async fn retry_limit_is_shared_by_status_connection_and_stream_failures() {
    let overloaded = run(ProviderKind::Anthropic, vec![sse(ANTHROPIC_OVERLOADED)]).await;
    assert!(
        matches!(
            overloaded.error(4),
            ProviderError::Overloaded { status: None, .. }
        ),
        "{overloaded:?}"
    );

    let mixed = run(
        ProviderKind::OpenRouter,
        vec![
            status(500, "", ""),
            sse(OPENAI_502),
            Reply::Drop,
            sse(OPENAI_502),
        ],
    )
    .await;
    assert!(
        matches!(mixed.error(4), ProviderError::Http { status: 502, .. }),
        "{mixed:?}"
    );
}

#[tokio::test]
async fn permanent_in_band_error_is_not_retried() {
    let out = run(
        ProviderKind::OpenRouter,
        vec![sse(
            "data: {\"error\":{\"code\":401,\"message\":\"bad key\"}}\n\n",
        )],
    )
    .await;
    assert!(matches!(out.error(1), ProviderError::Auth { .. }));
}

#[tokio::test]
async fn connection_dropped_before_the_response_recovers() {
    run(ProviderKind::OpenAi, vec![Reply::Drop, sse(OPENAI_OK)])
        .await
        .assert_reply("hello", 2);
}

/// Once the headers have arrived, the model may have run and been billed even
/// though nothing reached Shale, for example while it was reasoning.
#[tokio::test]
async fn response_that_breaks_off_without_a_server_error_is_never_sent_again() {
    const PROCESSING: &str = ": OPENROUTER PROCESSING\n\n";
    const GEMINI_PROMPT_ONLY: &str = "data: {\"usageMetadata\":{\"promptTokenCount\":3}}\n\n";
    let partial_event = r#"data: {"choices":[{"delta":{"content":"par"#;
    for (kind, part, reply) in [
        (ProviderKind::OpenRouter, PROCESSING, OPENAI_OK),
        (ProviderKind::OpenAi, OPENAI_ROLE, OPENAI_OK),
        (ProviderKind::OpenAi, partial_event, OPENAI_OK),
        (ProviderKind::Anthropic, ANTHROPIC_START, ANTHROPIC_OK),
        (ProviderKind::Google, GEMINI_PROMPT_ONLY, GEMINI_OK),
    ] {
        let lost = run(kind, vec![Reply::Cut(part.to_owned()), sse(reply)]).await;
        let err = lost.error(1);
        assert!(matches!(err, ProviderError::Network(_)), "{part}: {err:?}");
        assert!(
            err.to_string().contains("did not send the request again"),
            "{err}"
        );
    }
    for (kind, body, reply) in [
        (ProviderKind::OpenAi, "", OPENAI_OK),
        (ProviderKind::OpenRouter, PROCESSING, OPENAI_OK),
        (ProviderKind::OpenAi, OPENAI_ROLE, OPENAI_OK),
        (ProviderKind::Anthropic, ANTHROPIC_START, ANTHROPIC_OK),
        (ProviderKind::Google, GEMINI_PROMPT_ONLY, GEMINI_OK),
    ] {
        let ended = run(kind, vec![sse(body), sse(reply)]).await;
        let err = ended.error(1);
        assert!(
            matches!(err, ProviderError::Truncated(_)),
            "{body}: {err:?}"
        );
        assert!(
            err.to_string().contains("did not send the request again"),
            "{err}"
        );
    }

    // The same holds for a request that was already repeated for a good reason.
    let out = run(
        ProviderKind::OpenRouter,
        vec![
            sse(OPENAI_502),
            Reply::Cut(PROCESSING.to_owned()),
            sse(OPENAI_OK),
        ],
    )
    .await;
    assert!(matches!(out.error(2), ProviderError::Network(_)), "{out:?}");
}

#[tokio::test]
async fn reset_connection_recovers_and_refused_connection_fails_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    let base = format!("http://{address}/v1");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        // Closing with unread request bytes makes the kernel send a reset.
        let (sock, _) = listener.accept().await.expect("first");
        counter.fetch_add(1, Ordering::SeqCst);
        sock.readable().await.expect("request bytes");
        drop(sock);
        let (mut sock, _) = listener.accept().await.expect("second");
        counter.fetch_add(1, Ordering::SeqCst);
        read_request(&mut sock).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {SSE}\r\nconnection: close\r\n\r\n{OPENAI_OK}"
        );
        sock.write_all(response.as_bytes()).await.expect("reply");
        // The listener drops here, so later connections are refused.
    });
    let provider = build_provider(
        &config(ProviderKind::OpenAi, &base),
        Some(SecretKey::new("sk-test-559")),
    )
    .expect("build");
    run_with(provider.as_ref(), &hits, CancellationToken::new())
        .await
        .assert_reply("hello", 2);
    server.await.expect("server");

    let refused = run_with(provider.as_ref(), &hits, CancellationToken::new()).await;
    assert!(
        matches!(refused.error(2), ProviderError::Network(_)),
        "{refused:?}"
    );
    // Windows takes about two seconds to refuse a single connection, so compare
    // with a plain connect. Three retries would add at least 1.3 s of backoff.
    let started = Instant::now();
    TcpStream::connect(address)
        .await
        .expect_err("nothing listens here");
    let single_attempt = started.elapsed();
    assert!(
        refused.elapsed < single_attempt + Duration::from_secs(1),
        "one refusal takes {single_attempt:?}: {refused:?}"
    );
}

#[tokio::test]
async fn idle_timeout_is_not_retried() {
    let (base, hits) = serve(vec![Reply::Stall(OPENAI_ROLE.to_owned()), sse(OPENAI_OK)]).await;
    let provider = OpenAiProvider::new(
        &config(ProviderKind::OpenAi, &base),
        Some(SecretKey::new("sk-test-559")),
    )
    .expect("build")
    .with_idle_timeout(Duration::from_millis(200));
    let out = run_with(&provider, &hits, CancellationToken::new()).await;
    assert!(matches!(out.error(1), ProviderError::Network(_)), "{out:?}");
}

/// Runs `script` with header and idle timeouts of 400 ms.
async fn run_with_short_timeouts(script: Vec<Reply>) -> Outcome {
    let (base, hits) = serve(script).await;
    let limit = Duration::from_millis(400);
    let provider = OpenAiProvider::new(
        &config(ProviderKind::OpenAi, &base),
        Some(SecretKey::new("sk-test-559")),
    )
    .expect("build")
    .with_idle_timeout(limit);
    let request = request().with_response_header_timeout(limit);
    run_request(&provider, request, &hits, CancellationToken::new()).await
}

#[tokio::test]
async fn header_deadline_covers_repeated_requests_and_is_not_retried() {
    for (script, requests) in [
        (vec![Reply::Silent, sse(OPENAI_OK)], 1),
        (vec![sse(OPENAI_502), Reply::Silent, sse(OPENAI_OK)], 2),
    ] {
        let out = run_with_short_timeouts(script).await;
        let err = out.error(requests).to_string();
        assert!(err.contains("no response headers"), "{err}");
        assert!(out.elapsed < Duration::from_secs(10), "{out:?}");
    }
}

#[tokio::test]
async fn waiting_to_retry_does_not_count_as_server_silence() {
    let in_band = format!("data: {}\n\n", gemini_error(429, "1s"));
    for failure in [status(429, "retry-after: 1\r\n", "{}"), sse(&in_band)] {
        let out = run_with_short_timeouts(vec![failure, sse(OPENAI_OK)]).await;
        out.assert_reply("hello", 2);
        assert!(out.elapsed >= Duration::from_secs(1), "{out:?}");
    }
}

#[tokio::test]
async fn cancelling_a_stream_retry_wait_stops_at_once() {
    let body = format!("data: {}\n\n", gemini_error(429, "9s"));
    let (base, hits) = serve(vec![sse(&body)]).await;
    let provider = build_provider(
        &config(ProviderKind::Google, &base),
        Some(SecretKey::new("sk-test-559")),
    )
    .expect("build");
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        trigger.cancel();
    });
    let out = run_with(provider.as_ref(), &hits, cancel).await;
    assert_eq!(out.error(1), &ProviderError::Cancelled);
    assert!(out.elapsed < Duration::from_secs(5), "{out:?}");
}

// ---- #705: provider-stated delays ------------------------------------------

#[tokio::test]
async fn gemini_retry_info_sets_the_wait() {
    let in_band = format!("data: {}\n\n", gemini_error(429, "0.5s"));
    let (status_429, status_503, stream) = tokio::join!(
        run(
            ProviderKind::Google,
            vec![status(429, "", &gemini_error(429, "3s")), sse(GEMINI_OK)],
        ),
        run(
            ProviderKind::Google,
            vec![
                status(503, "", &format!("[{}]", gemini_error(503, "1.5s"))),
                sse(GEMINI_OK)
            ],
        ),
        run(ProviderKind::Google, vec![sse(&in_band), sse(GEMINI_OK)]),
    );
    // The default first backoff is at most 313 ms.
    for (out, at_least) in [(status_429, 3000), (status_503, 1500), (stream, 500)] {
        out.assert_reply("hello", 2);
        assert!(out.elapsed >= Duration::from_millis(at_least), "{out:?}");
    }
}

#[tokio::test]
async fn zero_provider_delay_is_treated_as_not_stated() {
    let body = gemini_error(429, "0s");
    let out = run(ProviderKind::Google, vec![status(429, "", &body)]).await;
    let err = out.error(4);
    assert_eq!(err.retry_after_secs(), None, "{err:?}");
    assert!(!err.to_string().contains("retry after"), "{err}");
    // Three default backoffs take at least 1312 ms.
    assert!(out.elapsed >= Duration::from_millis(1300), "{out:?}");
}

#[tokio::test]
async fn long_provider_delay_is_reported_instead_of_retried() {
    let body = gemini_error(429, "40s");
    let (from_status, in_band) = tokio::join!(
        run(ProviderKind::Google, vec![status(429, "", &body)]),
        run(
            ProviderKind::Google,
            vec![sse(&format!("data: {body}\n\n"))]
        ),
    );
    for out in [from_status, in_band] {
        let err = out.error(1);
        assert!(
            matches!(
                err,
                ProviderError::RateLimit {
                    retry_after_secs: Some(40),
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("retry after 40s"), "{err}");
    }

    for code in [503, 529] {
        let out = run(
            ProviderKind::Anthropic,
            vec![status(code, "retry-after: 30\r\n", "{}")],
        )
        .await;
        let err = out.error(1);
        assert_eq!(err.retry_after_secs(), Some(30), "{err:?}");
        assert!(err.is_transient());
        let rendered = err.to_string();
        assert!(
            rendered.starts_with("Anthropic: ")
                && rendered.contains(&format!("(HTTP {code})"))
                && rendered.contains("(retry after 30s)"),
            "{rendered}"
        );
    }
}

// ---- #560: 200 responses that are not event streams ------------------------

#[tokio::test]
async fn non_stream_success_bodies_are_explained_and_not_retried() {
    let openai_completion =
        r#"{"choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
    let anthropic_completion =
        r#"{"type":"message","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn"}"#;
    let json = "application/json; charset=utf-8";
    let page = "<html><body>Sign in</body></html>";
    for (kind, completion) in [
        (ProviderKind::OpenAiCompatible, openai_completion),
        (ProviderKind::Anthropic, anthropic_completion),
        (ProviderKind::Google, r#"{"candidates":[]}"#),
    ] {
        for (reply, expected) in [
            (ok("text/html; charset=utf-8", page), "HTML page"),
            (ok("text/plain", page), "HTML page"),
            (
                ok("text/html", &format!("\u{feff}\r\n {page}")),
                "HTML page",
            ),
            (ok("text/plain", "It works!"), "returned text/plain"),
            (ok(json, completion), "server ignored streaming"),
            (ok(json, r#"{"status":"up"}"#), "returned JSON"),
        ] {
            let out = run(kind, vec![reply]).await;
            let err = out.error(1);
            assert!(matches!(err, ProviderError::InvalidConfig(_)), "{err:?}");
            assert!(err.to_string().contains(expected), "{expected}: {err}");
            // Shale adds the version for Anthropic and Google by itself.
            let hint = err.to_string().contains("often needs /v1");
            let expects_hint =
                kind == ProviderKind::OpenAiCompatible && !expected.contains("ignored");
            assert_eq!(hint, expects_hint, "{err}");
        }

        for body in [
            r#"{"error":{"message":"model not loaded"}}"#,
            r#"{"error":"model not loaded"}"#,
            r#"{"detail":"model not loaded"}"#,
        ] {
            let out = run(kind, vec![ok(json, body)]).await;
            let err = out.error(1);
            assert!(err.to_string().contains("model not loaded"), "{err}");
            assert!(!err.is_transient(), "{err:?}");
        }
    }
}

#[tokio::test]
async fn json_error_body_keeps_its_classification() {
    let auth = run(
        ProviderKind::OpenAiCompatible,
        vec![ok(
            "application/json",
            r#"{"error":{"code":401,"message":"bad key"}}"#,
        )],
    )
    .await;
    assert!(matches!(auth.error(1), ProviderError::Auth { .. }));

    let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    run(
        ProviderKind::Anthropic,
        vec![ok("application/json", overloaded), sse(ANTHROPIC_OK)],
    )
    .await
    .assert_reply("hello", 2);
}

#[tokio::test]
async fn event_stream_with_a_wrong_or_missing_content_type_still_works() {
    for reply in [
        ok("text/plain", OPENAI_OK),
        ok("application/json", OPENAI_OK),
        // The default type of PHP, which small relays forget to change.
        ok("text/html; charset=UTF-8", OPENAI_OK),
        status(200, "", OPENAI_OK),
    ] {
        run(ProviderKind::OpenAiCompatible, vec![reply])
            .await
            .assert_reply("hello", 1);
    }
}

/// A gateway may put a whole upstream page into its error message.
#[tokio::test]
async fn long_server_messages_are_shortened() {
    let long = "x".repeat(5000);
    for (kind, error) in [
        (ProviderKind::OpenRouter, r#""code":400"#),
        (ProviderKind::Anthropic, r#""type":"invalid_request_error""#),
        (ProviderKind::Google, r#""code":400"#),
    ] {
        let body = format!(r#"{{"type":"error","error":{{{error},"message":"{long}"}}}}"#);
        for reply in [
            ok("application/json", &body),
            sse(&format!("data: {body}\n\n")),
        ] {
            let out = run(kind, vec![reply]).await;
            let err = out.error(1);
            assert!(
                matches!(err, ProviderError::Http { status: 400, .. }),
                "{err:?}"
            );
            let length = err.to_string().chars().count();
            assert!((600..700).contains(&length), "{length} characters");
        }
    }
}
