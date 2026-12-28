use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::Value;
use shale_core::provider::{ProviderConfig, ProviderKind, SecretKey};
use shale_net::{DnsPolicy, SystemProxySnapshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::ProviderError;
use crate::sse::{SseEvent, SseParser};
use crate::traits::StreamPart;

use super::body::{read_body_capped, read_body_strict, read_error_body_capped};
use super::client::{
    HardenedClient, HttpClientPool, HttpSendError, build_client, build_hardened_client,
    sensitive_header, shared_local_network_discovery_client, shared_loopback_discovery_client,
};
use super::http_date::{parse_http_date, utc_to_system_time};
use super::proxy::{ProxyMode, ProxySettings, honors_proxy_settings};
use super::request::{ReqCtx, get_json, send_request};
use super::retry::{
    RetryRule, retry_after_duration_at, retry_after_secs, retry_after_secs_at, retry_backoff_delay,
    take_retry,
};
use super::stream::{DriveState, Flow, SseDecoder, StreamRequest};
use super::url::{
    HostClass, canonical_origin, is_same_origin, validate_base_url, with_api_version,
};
use super::{
    CONNECT_TIMEOUT, MAX_AUTO_RETRY_WAIT_SECS, MAX_ERROR_BODY_BYTES, MAX_RETRY_AFTER_SECS,
    MAX_TRANSIENT_RETRIES, METADATA_TIMEOUT,
};

struct NoDecoder;

impl SseDecoder for NoDecoder {
    fn on_event(
        &mut self,
        _event: SseEvent,
        _out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError> {
        Ok(Flow::Continue)
    }

    fn on_eof(&mut self, _out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
        Ok(())
    }

    fn saw_output(&self) -> bool {
        false
    }
}

#[test]
fn progress_is_passed_on_only_after_a_quiet_time() {
    let start = Instant::now();
    let mut state = DriveState {
        request: StreamRequest {
            client: shared_loopback_discovery_client().unwrap().clone(),
            url: String::new(),
            headers: HeaderMap::new(),
            body: Value::Null,
            label: "test",
            secret: None,
            retry: RetryRule::Transient,
            max_event_bytes: crate::sse::MAX_EVENT_BYTES,
            attempts: 0,
            header_timeout: Duration::from_secs(60),
        },
        new_decoder: Box::new(|| NoDecoder),
        bytes: Box::pin(futures::stream::empty()),
        media_type: None,
        undecoded: Vec::new(),
        saw_event: false,
        replayable: true,
        server_reported: false,
        parser: SseParser::new(),
        decoder: NoDecoder,
        cancel: CancellationToken::new(),
        idle: Duration::from_secs(60),
        queue: VecDeque::new(),
        pending_err: None,
        done: false,
        events: Vec::new(),
        last_part_at: start,
    };
    let mut parts_at = |seconds: u64, parts: &[StreamPart]| {
        state.queue.extend(parts.iter().cloned());
        let now = start + Duration::from_secs(seconds);
        std::iter::from_fn(|| state.next_part(now)).collect::<Vec<_>>()
    };
    let text = StreamPart::Text("a".into());
    assert_eq!(parts_at(1, &[StreamPart::Progress]), []);
    assert_eq!(parts_at(20, &[StreamPart::Progress, text.clone()]), [text]);
    assert_eq!(parts_at(45, &[StreamPart::Progress]), []);
    assert_eq!(
        parts_at(50, &[StreamPart::Progress, StreamPart::Progress]),
        [StreamPart::Progress]
    );
}

#[test]
fn api_version_is_appended_only_when_the_last_segment_lacks_one() {
    for (base, expected) in [
        ("https://api.anthropic.com", "https://api.anthropic.com/v1"),
        ("https://api.anthropic.com/", "https://api.anthropic.com/v1"),
        (
            "https://api.anthropic.com/v1",
            "https://api.anthropic.com/v1",
        ),
        (
            "https://api.anthropic.com/v1/",
            "https://api.anthropic.com/v1",
        ),
        (
            "https://gw.example.com/anthropic",
            "https://gw.example.com/anthropic/v1",
        ),
        (
            "https://gw.example.com/v1/account/anthropic",
            "https://gw.example.com/v1/account/anthropic/v1",
        ),
        // A host or path that merely resembles a version is not one.
        ("https://v1", "https://v1/v1"),
        (
            "https://gw.example.com/vertex",
            "https://gw.example.com/vertex/v1",
        ),
        (
            "https://gw.example.com/v1beta",
            "https://gw.example.com/v1beta",
        ),
    ] {
        assert_eq!(with_api_version(base, "v1"), expected, "base {base}");
    }
}

#[test]
fn base_url_validation() {
    let ok = validate_base_url(ProviderKind::OpenAi, "", true).unwrap();
    assert_eq!(ok.url, "https://api.openai.com/v1");
    assert_eq!(ok.host_class, HostClass::Public);
    assert!(validate_base_url(ProviderKind::OpenAiCompatible, "", false).is_err());
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://api.example.com/v1",
            true
        )
        .is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8000/v1/",
            true
        )
        .is_ok()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://192.168.1.5:8000/v1",
            false
        )
        .is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "https://192.168.1.5:8000/v1",
            false
        )
        .is_ok()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://192.168.1.5:8000/v1",
            true
        )
        .is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "https://169.254.169.254/latest/meta-data",
            false
        )
        .is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "https://[fe80::1]/v1",
            false
        )
        .is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://0.0.0.0:8000/v1",
            false
        )
        .is_err()
    );
    assert!(
        validate_base_url(ProviderKind::OpenAiCompatible, "http://[::]:8000/v1", false).is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::OpenAiCompatible,
            "http://[::1]:8000/v1",
            false
        )
        .is_ok()
    );
    assert!(validate_base_url(ProviderKind::Ollama, "http://192.168.1.5:11434", false).is_ok());
    assert!(
        validate_base_url(ProviderKind::OpenAi, "https://u:p@api.openai.com/v1", true).is_err()
    );
    assert!(
        validate_base_url(
            ProviderKind::Google,
            "https://x.googleapis.com/v1beta?key=abc",
            true
        )
        .is_err()
    );
    assert!(validate_base_url(ProviderKind::OpenAi, "ftp://x", true).is_err());
    assert!(validate_base_url(ProviderKind::OpenAi, "not a url", true).is_err());
}

#[test]
fn sensitive_header_marks_value() {
    let key = SecretKey::new("abc");
    let hv = sensitive_header("Bearer ", &key, "OpenAI").unwrap();
    assert!(hv.is_sensitive());
    assert!(!format!("{hv:?}").contains("abc"));
    assert!(sensitive_header("", &SecretKey::new("bad\nkey"), "X").is_err());
}

fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(k, v) in pairs {
        map.insert(
            reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    map
}

#[test]
fn retry_after_parses_numeric_seconds_and_clamps_huge_floats() {
    let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

    assert_eq!(retry_after_secs(&HeaderMap::new()), None);
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", "0")])),
        Some(0)
    );
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", " 5 ")])),
        Some(5)
    );
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", "0.1")])),
        Some(1)
    );
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", "1.5")])),
        Some(2)
    );
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", "0.0")])),
        Some(0)
    );

    // Huge floats and integer overflows clamp cleanly to MAX_RETRY_AFTER_SECS, never u64::MAX.
    assert_eq!(
        retry_after_secs(&headers_with(&[("retry-after", "1e300")])),
        Some(MAX_RETRY_AFTER_SECS)
    );
    assert_eq!(
        retry_after_secs(&headers_with(&[(
            "retry-after",
            "9999999999999999999999999"
        )])),
        Some(MAX_RETRY_AFTER_SECS)
    );
    assert_eq!(
        retry_after_secs_at(&headers_with(&[("retry-after", "1e20")]), now),
        Some(MAX_RETRY_AFTER_SECS)
    );

    // Negative, NaN, infinite, empty, or garbage values are rejected.
    for bad in ["-1", "-0", "NaN", "inf", "-inf", "", "   ", "not-a-date"] {
        assert_eq!(
            retry_after_secs_at(&headers_with(&[("retry-after", bad)]), now),
            None,
            "expected None for `{bad}`"
        );
    }
}

#[test]
fn retry_after_parses_milliseconds_and_prefers_ms_precision() {
    let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

    let h_zero = headers_with(&[("retry-after-ms", "0")]);
    assert_eq!(retry_after_secs_at(&h_zero, now), Some(0));
    assert_eq!(retry_after_duration_at(&h_zero, now), Some(Duration::ZERO));

    let h_subsec = headers_with(&[("retry-after-ms", "250")]);
    assert_eq!(retry_after_secs_at(&h_subsec, now), Some(1));
    assert_eq!(
        retry_after_duration_at(&h_subsec, now),
        Some(Duration::from_millis(250))
    );

    let h_exact = headers_with(&[("retry-after-ms", "2000")]);
    assert_eq!(retry_after_secs_at(&h_exact, now), Some(2));
    assert_eq!(
        retry_after_duration_at(&h_exact, now),
        Some(Duration::from_secs(2))
    );

    let h_huge = headers_with(&[("retry-after-ms", "1e300")]);
    assert_eq!(
        retry_after_secs_at(&h_huge, now),
        Some(MAX_RETRY_AFTER_SECS)
    );

    // When both headers are present, valid retry-after-ms provides sub-second precision.
    let h_both = headers_with(&[("retry-after", "1"), ("retry-after-ms", "125")]);
    assert_eq!(
        retry_after_duration_at(&h_both, now),
        Some(Duration::from_millis(125))
    );

    // Invalid retry-after-ms falls back cleanly to Retry-After.
    let h_fallback = headers_with(&[("retry-after", "4"), ("retry-after-ms", "bogus")]);
    assert_eq!(retry_after_secs_at(&h_fallback, now), Some(4));
}

#[test]
fn retry_after_parses_rfc9110_http_dates() {
    let now = utc_to_system_time(2026, 12, 13, 10, 40, 0).unwrap();

    // IMF-fixdate (future, exact, past, far-future clamped).
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:40:07 GMT")]),
            now
        ),
        Some(7)
    );
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:40:00 GMT")]),
            now
        ),
        Some(0)
    );
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sun, 13 Dec 2026 10:35:00 GMT")]),
            now
        ),
        Some(0)
    );
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sun, 13 Dec 2099 10:40:00 GMT")]),
            now
        ),
        Some(MAX_RETRY_AFTER_SECS)
    );

    // RFC 850 obsolete format.
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sunday, 13-Dec-26 10:40:12 GMT")]),
            now
        ),
        Some(12)
    );

    // ANSI C asctime() format.
    assert_eq!(
        retry_after_secs_at(
            &headers_with(&[("retry-after", "Sun Dec 13 10:40:19 2026")]),
            now
        ),
        Some(19)
    );

    // Leap year validation.
    assert!(parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT").is_some());
    assert!(parse_http_date("Sun, 29 Feb 2026 00:00:00 GMT").is_none());
}

#[test]
fn retry_backoff_is_bounded_and_jittered() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..32 {
        let d0 = retry_backoff_delay(0);
        assert!(d0 >= Duration::from_millis(187) && d0 <= Duration::from_millis(313));
        seen.insert(d0.as_millis());
    }
    assert!(seen.len() > 1, "expected jittered delays to vary");

    let d1 = retry_backoff_delay(1);
    assert!(d1 >= Duration::from_millis(375) && d1 <= Duration::from_millis(625));

    let d2 = retry_backoff_delay(2);
    assert!(d2 >= Duration::from_millis(750) && d2 <= Duration::from_millis(1250));

    let d_high = retry_backoff_delay(20);
    assert!(d_high <= Duration::from_secs(MAX_AUTO_RETRY_WAIT_SECS));
}

#[tokio::test]
async fn read_error_body_capped_enforces_timeout_and_cancel() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 1000\r\n\r\npartial-err",
                    )
                    .await;
                let _ = sock.flush().await;
                // Hold connection open so the client blocks waiting for the rest of the body.
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });

    let client = build_client(true, None, CONNECT_TIMEOUT, DnsPolicy::LoopbackOnly).unwrap();
    let url = format!("http://{addr}/");

    // 1. Bounded timeout returns partial body instead of hanging.
    let resp = client.get(&url).send().await.unwrap();
    let t0 = tokio::time::Instant::now();
    let body = read_error_body_capped(
        resp,
        MAX_ERROR_BODY_BYTES,
        Duration::from_millis(80),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(body, "partial-err");
    assert!(t0.elapsed() < Duration::from_millis(500));

    // 2. Cancellation token aborts immediately with ProviderError::Cancelled.
    let resp2 = client.get(&url).send().await.unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });
    let t1 = tokio::time::Instant::now();
    let err = read_error_body_capped(
        resp2,
        MAX_ERROR_BODY_BYTES,
        Duration::from_secs(10),
        &cancel,
    )
    .await
    .expect_err("cancellation must abort stalled error body");
    assert_eq!(err, ProviderError::Cancelled);
    assert!(t1.elapsed() < Duration::from_millis(500));

    srv.abort();
}

#[tokio::test]
async fn read_body_strict_rejects_oversized_responses() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = tokio::spawn(async move {
        // 1. Oversized Content-Length header.
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                .await;
            let _ = sock.write_all(&vec![b'x'; 1024]).await;
        }
        // 2. Oversized chunked transfer encoding (no Content-Length header).
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await;
            let _ = sock
                .write_all(b"40\r\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n0\r\n\r\n")
                .await;
        }
    });

    let client = build_client(
        true,
        Some(METADATA_TIMEOUT),
        CONNECT_TIMEOUT,
        DnsPolicy::LoopbackOnly,
    )
    .unwrap();
    let url = format!("http://{addr}/");
    let ctx = ReqCtx {
        label: "TestProvider",
        secret: None,
        retry: RetryRule::Transient,
    };

    let resp1 = client.get(&url).send().await.unwrap();
    let err1 = read_body_strict(resp1, 32, &ctx)
        .await
        .expect_err("oversized Content-Length must fail");
    assert!(
        matches!(err1, ProviderError::Protocol(ref m) if m.contains("exceeds 32 byte limit")),
        "got {err1:?}"
    );

    let resp2 = client.get(&url).send().await.unwrap();
    let err2 = read_body_strict(resp2, 32, &ctx)
        .await
        .expect_err("oversized chunked body must fail");
    assert!(
        matches!(err2, ProviderError::Protocol(ref m) if m.contains("exceeds 32 byte limit")),
        "got {err2:?}"
    );

    srv.abort();
}

struct FixedResolver {
    addrs: Vec<SocketAddr>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl Resolve for FixedResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let addrs = self.addrs.clone();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

#[tokio::test]
async fn system_snapshot_preflights_proxied_targets_and_direct_does_not() {
    use std::sync::atomic::Ordering;

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let resolver = Arc::new(FixedResolver {
        addrs: vec![SocketAddr::new(
            IpAddr::V4(std::net::Ipv4Addr::new(169, 254, 169, 254)),
            0,
        )],
        calls: Arc::clone(&calls),
    });
    let snapshot =
        shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
    let client = build_hardened_client(
        ProxyMode::System(snapshot),
        Some(Duration::from_secs(1)),
        Duration::from_secs(1),
        DnsPolicy::PublicOnly,
        Some(resolver),
    )
    .expect("client");
    let url = Url::parse("https://rebind.example.com/v1").expect("url");
    let err = client.preflight(&url).await.expect_err("metadata IP");
    assert!(
        err.to_string().contains("blocked by SSRF policy"),
        "unexpected preflight error: {err}"
    );
    assert!(calls.load(Ordering::SeqCst) >= 1);

    let quiet = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let direct = build_hardened_client(
        ProxyMode::direct(),
        Some(Duration::from_secs(1)),
        Duration::from_secs(1),
        DnsPolicy::PublicOnly,
        Some(Arc::new(FixedResolver {
            addrs: vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                0,
            )],
            calls: Arc::clone(&quiet),
        })),
    )
    .expect("direct client");
    direct
        .preflight(&url)
        .await
        .expect("direct skips preflight");
    assert_eq!(quiet.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn direct_request_to_the_proxy_hostname_keeps_the_target_policy() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind canary");
    let port = listener.local_addr().expect("canary addr").port();
    // `NO_PROXY` sends this target straight to the host that also runs the
    // proxy, so the proxy's exemption must not apply.
    let snapshot = shale_net::SystemProxySnapshot::from_values(
        "",
        &format!("http://gateway.example.com:{port}"),
        "",
        "gateway.example.com",
        false,
    );
    let client = build_hardened_client(
        ProxyMode::System(snapshot),
        Some(Duration::from_secs(2)),
        Duration::from_secs(2),
        DnsPolicy::PublicOnly,
        Some(Arc::new(FixedResolver {
            addrs: vec![SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                0,
            )],
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })),
    )
    .expect("client");
    assert!(client.proxied_client.is_some());

    let err = client
        .get(format!("https://gateway.example.com:{port}/v1"))
        .send()
        .await
        .expect_err("loopback target");
    assert!(
        format!("{err:?}").contains("blocked by SSRF policy"),
        "{err:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "blocked target was dialled"
    );
}

/// Resolves each listed name to its address and anything else to nothing.
struct NamedResolver(Vec<(&'static str, &'static str)>);

impl Resolve for NamedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let addrs: Vec<SocketAddr> = self
            .0
            .iter()
            .filter(|(host, _)| *host == name.as_str())
            .map(|(_, ip)| SocketAddr::new(ip.parse().expect("ip"), 0))
            .collect();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

/// Answers every connection with `502` and records each request head.
async fn recording_proxy() -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy");
    let port = listener.local_addr().expect("proxy addr").port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = BufReader::new(socket);
            let mut head = String::new();
            while socket.read_line(&mut head).await.is_ok_and(|read| read > 2) {}
            recorded.lock().expect("request log").push(head);
            let _ = socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
                .await;
        }
    });
    (port, seen)
}

fn os_proxied_client(
    proxy: &str,
    bypass: &[&str],
    names: Vec<(&'static str, &'static str)>,
) -> HardenedClient {
    let settings = shale_net::OsProxySettings::new(None, Some(proxy), bypass, false)
        .expect("OS proxy settings");
    build_hardened_client(
        ProxyMode::System(SystemProxySnapshot::from_os_settings(settings, "")),
        Some(Duration::from_secs(2)),
        Duration::from_secs(2),
        DnsPolicy::PublicOnly,
        Some(Arc::new(NamedResolver(names))),
    )
    .expect("client")
}

#[tokio::test]
async fn os_proxy_is_dialed_only_after_the_target_passes_dns_policy() {
    let (port, seen) = recording_proxy().await;
    // The proxy name resolves to loopback, which `PublicOnly` forbids for
    // targets but must not stop the proxy itself from being reached.
    let client = os_proxied_client(
        &format!("localhost:{port}"),
        &["direct.example.com"],
        vec![
            ("localhost", "127.0.0.1"),
            ("api.example.com", "93.184.216.34"),
            ("metadata.example.com", "169.254.169.254"),
            ("lan.example.com", "10.0.0.5"),
            ("direct.example.com", "10.0.0.5"),
        ],
    );

    for blocked in ["metadata.example.com", "lan.example.com"] {
        let sent = client.get(format!("https://{blocked}/")).send().await;
        assert!(
            matches!(&sent, Err(HttpSendError::Preflight(err))
                if err.to_string().contains("blocked by SSRF policy")),
            "{blocked}: {sent:?}"
        );
    }
    // A bypassed host is dialed directly, so connect-time pinning rejects it.
    let sent = client.get("https://direct.example.com/").send().await;
    let Err(HttpSendError::Transport(err)) = sent else {
        panic!("bypassed private target must fail at connect time: {sent:?}");
    };
    assert!(
        format!("{err:?}").contains("blocked by SSRF policy"),
        "{err:?}"
    );
    assert!(
        seen.lock().expect("request log").is_empty(),
        "a blocked or bypassed target was sent to the proxy"
    );

    client
        .get("https://api.example.com/")
        .header("authorization", "Bearer sk-secret")
        .send()
        .await
        .expect_err("the fake proxy refuses the tunnel");
    let seen = seen.lock().expect("request log");
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].starts_with("CONNECT api.example.com:443 HTTP/1.1\r\n"));
    // The proxy only opens a tunnel. The key travels inside its TLS session.
    assert!(!seen[0].to_ascii_lowercase().contains("authorization"));
    assert!(!seen[0].contains("sk-secret"));
}

#[tokio::test]
async fn os_proxy_host_dns_exemption_covers_only_the_proxy_name() {
    let guard = |ip: &'static str| {
        let client = os_proxied_client(
            "proxy.corp.example:8080",
            &["proxy.corp.example"],
            vec![("proxy.corp.example", ip), ("other.corp.example", ip)],
        );
        assert!(client.proxied_client.is_some());
        client.guard
    };
    let name = |host: &str| host.parse::<Name>().expect("name");
    let proxied = Url::parse("https://api.example.com/").expect("url");
    let resolver = guard("10.0.0.8").resolver_for(&proxied);
    assert!(resolver.resolve(name("proxy.corp.example")).await.is_ok());
    assert!(resolver.resolve(name("other.corp.example")).await.is_err());
    let metadata = guard("169.254.169.254").resolver_for(&proxied);
    assert!(metadata.resolve(name("proxy.corp.example")).await.is_err());

    // The bypass list makes a request to the proxy's own name direct, so it
    // must not inherit the exemption.
    let client = os_proxied_client(
        "proxy.corp.example:8080",
        &["proxy.corp.example"],
        vec![("proxy.corp.example", "10.0.0.8")],
    );
    let sent = client.get("https://proxy.corp.example/").send().await;
    let Err(HttpSendError::Transport(err)) = sent else {
        panic!("direct private target must fail at connect time: {sent:?}");
    };
    assert!(
        format!("{err:?}").contains("blocked by SSRF policy"),
        "{err:?}"
    );
}

#[test]
fn pool_builds_new_clients_when_the_os_proxy_changes() {
    let settings = |proxy: &str| {
        let os = shale_net::OsProxySettings::new(None, Some(proxy), [""; 0], false);
        ProxySettings::from_snapshot(SystemProxySnapshot::from_os_settings(
            os.expect("OS proxy settings"),
            "",
        ))
    };
    let target = Url::parse("https://api.example.com/").expect("url");
    let proxy_of = |pool: &HttpClientPool| {
        let (stream, _) = pool
            .get_or_build(false, DnsPolicy::PublicOnly)
            .expect("client");
        assert!(stream.guard.is_proxied(&target));
        format!("{:?}", stream.guard)
    };
    let pool = HttpClientPool::new();
    pool.get_or_build(true, DnsPolicy::LoopbackOnly)
        .expect("direct client");

    let first = settings("first.corp:1");
    assert!(proxy_of(&pool.with_proxy_settings(first.clone())).contains("first.corp"));
    assert!(proxy_of(&pool.with_proxy_settings(first.clone())).contains("first.corp"));
    assert_eq!(pool.len(), 2, "unchanged settings must reuse the client");

    let second = settings("second.corp:1");
    assert_ne!(first.fingerprint(), second.fingerprint());
    let client = proxy_of(&pool.with_proxy_settings(second));
    assert!(client.contains("second.corp") && !client.contains("first.corp"));
    assert_eq!(pool.len(), 2, "the outdated client must be dropped");
}

#[test]
fn only_public_endpoints_of_cloud_providers_honor_the_proxy() {
    for (kind, base_url, honors) in [
        (ProviderKind::OpenAi, "", true),
        (
            ProviderKind::OpenAiCompatible,
            "https://llm.example.com/v1",
            true,
        ),
        (
            ProviderKind::OpenAiCompatible,
            "https://192.168.1.20/v1",
            false,
        ),
        (
            ProviderKind::OpenAiCompatible,
            "https://gateway.lan/v1",
            false,
        ),
        (
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:4000/v1",
            false,
        ),
        (ProviderKind::Ollama, "https://ollama.example.com", false),
    ] {
        let mut config = ProviderConfig::for_kind(kind);
        config.base_url = base_url.to_owned();
        assert_eq!(
            honors_proxy_settings(&config),
            honors,
            "{kind:?} {base_url}"
        );
    }
}

struct HangResolver;

impl Resolve for HangResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        Box::pin(async { std::future::pending().await })
    }
}

#[tokio::test]
async fn preflight_uses_the_client_timeout_when_dns_stalls() {
    let snapshot =
        shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
    let client = build_hardened_client(
        ProxyMode::System(snapshot),
        Some(Duration::from_millis(40)),
        Duration::from_millis(40),
        DnsPolicy::PublicOnly,
        Some(Arc::new(HangResolver)),
    )
    .expect("client");
    let url = Url::parse("https://rebind.example.com/v1").expect("url");
    let started = tokio::time::Instant::now();
    let err = client.preflight(&url).await.expect_err("stalled DNS");
    assert!(
        matches!(err, shale_net::PreflightError::TimedOut { .. }),
        "unexpected error: {err}"
    );
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn http_client_pool_reuses_same_policy_and_segregates_dns_policies() {
    use shale_core::provider::ProviderConfig;

    let pool = HttpClientPool::new();
    assert!(pool.is_empty());

    let openai = ProviderConfig::for_kind(ProviderKind::OpenAi);
    let anthropic = ProviderConfig::for_kind(ProviderKind::Anthropic);
    let google = ProviderConfig::for_kind(ProviderKind::Google);

    let _p1 = crate::build_provider_with_pool(&openai, Some(SecretKey::new("sk-1")), &pool)
        .expect("openai");
    assert_eq!(pool.len(), 1);

    let _p2 = crate::build_provider_with_pool(&anthropic, Some(SecretKey::new("sk-2")), &pool)
        .expect("anthropic");
    let _p3 = crate::build_provider_with_pool(&google, Some(SecretKey::new("sk-3")), &pool)
        .expect("google");
    assert_eq!(
        pool.len(),
        1,
        "public cloud providers must share one pooled (stream, meta) client pair"
    );

    let mut ollama_loopback = ProviderConfig::for_kind(ProviderKind::Ollama);
    ollama_loopback.base_url = "http://127.0.0.1:11434".to_owned();
    let _p4 =
        crate::build_provider_with_pool(&ollama_loopback, None, &pool).expect("ollama loopback");
    assert_eq!(
        pool.len(),
        2,
        "loopback policy must be segregated from public policy"
    );

    let mut ollama_lan = ProviderConfig::for_kind(ProviderKind::Ollama);
    ollama_lan.base_url = "http://192.168.1.50:11434".to_owned();
    let _p5 = crate::build_provider_with_pool(&ollama_lan, None, &pool).expect("ollama lan");
    assert_eq!(
        pool.len(),
        3,
        "local-network policy must be segregated from loopback and public policies"
    );

    let mut custom_lan_https = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    custom_lan_https.base_url = "https://192.168.1.50/v1".to_owned();
    let _p6 =
        crate::build_provider_with_pool(&custom_lan_https, Some(SecretKey::new("sk-lan")), &pool)
            .expect("custom lan https");
    assert_eq!(
        pool.len(),
        4,
        "PrivateOrPublic policy must be segregated from all other policies"
    );
}

#[tokio::test]
async fn http_client_pool_reuses_tcp_keepalive_connection_across_rebuilt_providers() {
    use std::sync::atomic::AtomicUsize;

    use shale_core::provider::ProviderConfig;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let auth_headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    let accepts_srv = Arc::clone(&accepts);
    let requests_srv = Arc::clone(&requests);
    let auth_srv = Arc::clone(&auth_headers);

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let requests_conn = Arc::clone(&requests_srv);
            let auth_conn = Arc::clone(&auth_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req_text = String::from_utf8_lossy(&buf[..n]);
                    for line in req_text.lines() {
                        if let Some(val) = line
                            .strip_prefix("authorization: ")
                            .or_else(|| line.strip_prefix("Authorization: "))
                        {
                            auth_conn.lock().expect("lock").push(val.trim().to_owned());
                        }
                    }
                    requests_conn.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"data":[{"id":"gpt-4o"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let pool = HttpClientPool::new();
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = format!("http://{addr}/v1");

    let p1 = crate::build_provider_with_pool(&cfg, Some(SecretKey::new("sk-first")), &pool)
        .expect("provider 1");
    let p2 = crate::build_provider_with_pool(&cfg, Some(SecretKey::new("sk-second")), &pool)
        .expect("provider 2");
    assert_eq!(pool.len(), 1);

    let m1 = p1.list_models().await.expect("list_models 1");
    let m2 = p2.list_models().await.expect("list_models 2");
    assert_eq!(m1.len(), 1);
    assert_eq!(m2.len(), 1);

    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "rebuilt providers sharing HttpClientPool must reuse the keep-alive TCP connection"
    );
    let seen = auth_headers.lock().expect("lock").clone();
    assert_eq!(seen, vec!["Bearer sk-first", "Bearer sk-second"]);

    server.abort();
}

#[test]
fn shared_discovery_clients_reuse_instance_and_segregate_dns_policies() {
    let lb1 = shared_loopback_discovery_client().expect("loopback discovery client 1");
    let lb2 = shared_loopback_discovery_client().expect("loopback discovery client 2");
    assert!(
        std::ptr::eq(lb1, lb2),
        "repeated LoopbackOnly discovery calls must reuse the same HardenedClient instance"
    );

    let lan1 = shared_local_network_discovery_client().expect("local-network discovery client 1");
    let lan2 = shared_local_network_discovery_client().expect("local-network discovery client 2");
    assert!(
        std::ptr::eq(lan1, lan2),
        "repeated LocalNetwork discovery calls must reuse the same HardenedClient instance"
    );

    assert!(
        !std::ptr::eq(lb1, lan1),
        "LoopbackOnly and LocalNetwork discovery clients must remain distinct instances"
    );
}

/// A server that accepts the connection but never finishes the TLS handshake
/// runs into the connect timeout without any external network access.
#[tokio::test]
async fn connect_timeouts_are_repeated_for_streams_but_not_for_metadata() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let url = format!("https://{}/v1", listener.local_addr().expect("addr"));
    let connections = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&connections);
    let server = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            open.push(sock);
        }
    });
    let client = build_client(
        true,
        None,
        Duration::from_millis(200),
        DnsPolicy::LoopbackOnly,
    )
    .expect("client");
    let ctx = ReqCtx {
        label: "Test",
        secret: None,
        retry: RetryRule::Transient,
    };

    let err = get_json(|| client.get(&url), &ctx)
        .await
        .expect_err("no handshake");
    assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
    assert_eq!(connections.swap(0, Ordering::SeqCst), 1);

    let err = send_request(
        || client.post(&url),
        &ctx,
        &CancellationToken::new(),
        &mut 0,
        Some(Duration::from_secs(30)),
    )
    .await
    .expect_err("no handshake");
    assert!(matches!(err, ProviderError::Network(_)), "{err:?}");
    assert_eq!(
        connections.load(Ordering::SeqCst),
        u64::from(MAX_TRANSIENT_RETRIES) + 1
    );
    server.abort();
}

#[test]
fn zero_provider_delay_uses_the_normal_backoff() {
    for stated in [None, Some(Duration::ZERO)] {
        let mut attempts = 0;
        let wait = take_retry(&mut attempts, stated).expect("retry");
        assert!(wait >= Duration::from_millis(150), "{stated:?}: {wait:?}");
    }
    let stated = Duration::from_millis(30);
    assert_eq!(take_retry(&mut 0, Some(stated)), Some(stated));
}

#[tokio::test]
async fn hardened_request_timeout_bounds_proxied_dns_preflight_and_transport() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // 1. Proxied DNS preflight respects per-request `.timeout(...)` even when the
    //    shared client itself has no total timeout and a long connect timeout.
    let snapshot =
        shale_net::SystemProxySnapshot::from_values("", "http://127.0.0.1:9", "", "", false);
    let proxied_client = build_hardened_client(
        ProxyMode::System(snapshot),
        None,
        CONNECT_TIMEOUT,
        DnsPolicy::PublicOnly,
        Some(Arc::new(HangResolver)),
    )
    .expect("proxied client");

    let started = tokio::time::Instant::now();
    let err = proxied_client
        .get("https://rebind.example.com/v1")
        .timeout(Duration::from_millis(50))
        .send()
        .await
        .expect_err("stalled proxied DNS must respect per-request timeout");
    assert!(
        matches!(
            err,
            HttpSendError::Preflight(shale_net::PreflightError::TimedOut { timeout })
                if timeout == Duration::from_millis(50)
        ),
        "expected preflight timeout with 50ms budget, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "per-request preflight timeout took too long: {:?}",
        started.elapsed()
    );

    // 2. Direct shared client (no client-level total timeout) enforces per-request
    //    `.timeout(...)` on both stalled response headers and stalled response bodies.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let srv = tokio::spawn(async move {
        // Request 1: stall before sending any response headers.
        if let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
        }
        // Request 2: send headers immediately, then stall mid-body.
        if let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut req_buf = [0u8; 512];
                let _ = sock.read(&mut req_buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n{\"partial\":")
                    .await;
                let _ = sock.flush().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
        }
    });

    let client = shared_loopback_discovery_client().expect("shared loopback client");
    let url = format!("http://{addr}/probe");

    let t0 = tokio::time::Instant::now();
    let header_err = client
        .get(&url)
        .timeout(Duration::from_millis(60))
        .send()
        .await
        .expect_err("stalled headers must time out");
    assert!(
        matches!(header_err, HttpSendError::Transport(ref e) if e.is_timeout()),
        "expected transport timeout on stalled headers, got {header_err:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "stalled headers exceeded per-request timeout: {:?}",
        t0.elapsed()
    );

    let t1 = tokio::time::Instant::now();
    let resp = client
        .get(&url)
        .timeout(Duration::from_millis(80))
        .send()
        .await
        .expect("headers arrive immediately");
    let partial = read_body_capped(resp, 4096).await;
    assert_eq!(partial, "{\"partial\":");
    assert!(
        t1.elapsed() < Duration::from_millis(500),
        "stalled body exceeded per-request timeout: {:?}",
        t1.elapsed()
    );

    srv.abort();
}

#[test]
fn azure_openai_host_detection_rejects_spoofing_and_unrelated_hosts() {
    use super::url::is_azure_openai_host;

    for yes in [
        "https://contoso.openai.azure.com/openai/v1",
        "https://CONTOSO-PROD.OPENAI.AZURE.COM/openai/deployments/gpt-4o",
        "https://contoso.openai.azure.com./openai/v1",
        "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o",
        "https://region.contoso.openai.azure.com:443/openai/v1",
    ] {
        let parsed = Url::parse(yes).expect("url");
        assert!(is_azure_openai_host(&parsed), "expected match for {yes}");
    }

    for no in [
        "https://openai.azure.com/openai/v1",
        "https://cognitiveservices.azure.com/openai/v1",
        "https://evil-openai.azure.com/openai/v1",
        "https://evil-cognitiveservices.azure.com/openai/v1",
        "https://fakeopenai.azure.com.evil.example/v1",
        "https://contoso.openai.azure.com.evil.example/openai/deployments/gpt-4o",
        "https://models.inference.ai.azure.com/chat/completions",
        "https://api.openai.com/v1",
        "https://127.0.0.1:8080/openai/deployments/gpt-4o",
    ] {
        let parsed = Url::parse(no).expect("url");
        assert!(!is_azure_openai_host(&parsed), "expected reject for {no}");
    }
}

#[test]
fn azure_openai_base_url_query_validation_and_join_url() {
    use super::url::{DEFAULT_AZURE_OPENAI_API_VERSION, join_url, with_azure_api_version};

    // Valid single api-version query on Azure OpenAI hosts is normalized & preserved.
    let validated = validate_base_url(
        ProviderKind::OpenAiCompatible,
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o/?api-version=2025-01-01-preview",
        true,
    )
    .expect("valid azure deployment url with api-version");
    assert_eq!(
        validated.url,
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2025-01-01-preview"
    );
    assert_eq!(
        with_azure_api_version(join_url(&validated.url, "chat/completions")),
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview"
    );

    // Case-insensitive existing API-VERSION must not be duplicated.
    let upper = validate_base_url(
        ProviderKind::OpenAiCompatible,
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?API-VERSION=2024-06-01",
        true,
    )
    .expect("valid azure url with uppercase API-VERSION");
    assert_eq!(
        with_azure_api_version(join_url(&upper.url, "chat/completions")),
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o/chat/completions?API-VERSION=2024-06-01"
    );

    // Missing api-version on deployment URL appends default GA version.
    assert_eq!(
        with_azure_api_version(join_url(
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o",
            "chat/completions"
        )),
        format!(
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version={DEFAULT_AZURE_OPENAI_API_VERSION}"
        )
    );
    assert_eq!(
        with_azure_api_version(join_url(
            "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o",
            "chat/completions"
        )),
        format!(
            "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o/chat/completions?api-version={DEFAULT_AZURE_OPENAI_API_VERSION}"
        )
    );

    // Azure /openai/v1 and non-Azure/spoofed deployment paths do not get api-version added.
    for untouched in [
        "https://contoso.openai.azure.com/openai/v1/chat/completions",
        "https://contoso.openai.azure.com/openai/deployments",
        "https://contoso.openai.azure.com/openai/deployments/",
        "https://fakeopenai.azure.com.evil.example/openai/deployments/gpt-4o/chat/completions",
    ] {
        assert_eq!(
            with_azure_api_version(untouched.to_owned()),
            untouched,
            "{untouched}"
        );
    }

    // Disallowed queries, fragments, duplicates, and non-Azure query strings remain rejected.
    for bad in [
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-key=secret",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21&key=secret",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21&api-version=2025-01-01-preview",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21;key=secret",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024%26key%3D1",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21#frag",
        "https://fakeopenai.azure.com.evil.example/openai/deployments/gpt-4o?api-version=2024-10-21",
        "https://api.openai.com/v1?api-version=2024-10-21",
        "http://contoso.openai.azure.com/openai/deployments/gpt-4o",
    ] {
        assert!(
            validate_base_url(ProviderKind::OpenAiCompatible, bad, true).is_err(),
            "expected rejection for {bad}"
        );
    }
}

#[test]
fn insert_openai_auth_header_handles_azure_api_key_jwt_and_bearer_prefix() {
    use reqwest::header::AUTHORIZATION;

    use super::client::insert_openai_auth_header;

    let azure_dep = "https://contoso.openai.azure.com/openai/deployments/gpt-4o";
    let azure_v1 = "https://contoso.openai.azure.com/openai/v1";
    let azure_cog = "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o";
    let spoofed = "https://fakeopenai.azure.com.evil.example/v1";
    let github_models = "https://models.inference.ai.azure.com";
    let entra_jwt = "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJodHRwczovL2NvZ25pdGl2ZXNlcnZpY2VzLmF6dXJlLmNvbSJ9.signature_part";

    // Azure API keys -> sensitive api-key header only.
    for url in [azure_dep, azure_v1, azure_cog] {
        let mut headers = HeaderMap::new();
        let key = SecretKey::new("azure-api-key-canary-123456");
        insert_openai_auth_header(&mut headers, url, &key, "OpenAI-Compatible").unwrap();
        let api_key = headers.get("api-key").expect("api-key header");
        assert!(api_key.is_sensitive());
        assert!(!format!("{api_key:?}").contains("azure-api-key-canary-123456"));
        assert_eq!(api_key.to_str().unwrap(), "azure-api-key-canary-123456");
        assert!(headers.get(AUTHORIZATION).is_none());
    }

    // Entra ID JWT -> sensitive Authorization: Bearer <jwt>, no api-key.
    let mut jwt_headers = HeaderMap::new();
    insert_openai_auth_header(
        &mut jwt_headers,
        azure_dep,
        &SecretKey::new(entra_jwt),
        "OpenAI-Compatible",
    )
    .unwrap();
    let auth = jwt_headers.get(AUTHORIZATION).expect("authorization");
    assert!(auth.is_sensitive());
    assert_eq!(auth.to_str().unwrap(), format!("Bearer {entra_jwt}"));
    assert!(jwt_headers.get("api-key").is_none());

    // Explicitly prefixed Bearer token -> single Bearer prefix, no api-key.
    let mut bearer_headers = HeaderMap::new();
    insert_openai_auth_header(
        &mut bearer_headers,
        azure_dep,
        &SecretKey::new("bearer explicit-entra-token"),
        "OpenAI-Compatible",
    )
    .unwrap();
    let auth = bearer_headers.get(AUTHORIZATION).expect("authorization");
    assert!(auth.is_sensitive());
    assert_eq!(auth.to_str().unwrap(), "Bearer explicit-entra-token");
    assert!(bearer_headers.get("api-key").is_none());

    // Empty Bearer prefix is rejected.
    let mut empty_bearer = HeaderMap::new();
    assert!(
        insert_openai_auth_header(
            &mut empty_bearer,
            azure_dep,
            &SecretKey::new("Bearer   "),
            "OpenAI-Compatible",
        )
        .is_err()
    );

    // Non-ASCII prefix must not panic.
    let mut utf8_headers = HeaderMap::new();
    let _ = insert_openai_auth_header(
        &mut utf8_headers,
        azure_dep,
        &SecretKey::new("ééééééé"),
        "OpenAI-Compatible",
    );

    // Non-Azure, spoofed host, and GitHub Models keep standard Authorization: Bearer.
    for url in [spoofed, github_models, "https://api.openai.com/v1"] {
        let mut headers = HeaderMap::new();
        insert_openai_auth_header(
            &mut headers,
            url,
            &SecretKey::new("sk-non-azure"),
            "OpenAI-Compatible",
        )
        .unwrap();
        let auth = headers.get(AUTHORIZATION).expect("authorization");
        assert!(auth.is_sensitive());
        assert_eq!(auth.to_str().unwrap(), "Bearer sk-non-azure");
        assert!(headers.get("api-key").is_none());
    }
}

#[test]
fn canonical_origin_and_is_same_origin_compare_scheme_host_and_port() {
    assert_eq!(
        canonical_origin("HTTPS://API.OPENAI.COM:443/v1/"),
        Some("https://api.openai.com".to_owned())
    );
    assert_eq!(
        canonical_origin("https://API.OPENAI.COM:443/v1/"),
        Some("https://api.openai.com".to_owned())
    );
    assert_eq!(
        canonical_origin("http://127.0.0.1:80/v1"),
        Some("http://127.0.0.1".to_owned())
    );
    assert_eq!(
        canonical_origin("http://[::1]:11434/v1"),
        Some("http://[::1]:11434".to_owned())
    );
    assert_eq!(
        canonical_origin(
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21"
        ),
        Some("https://contoso.openai.azure.com".to_owned())
    );

    assert!(is_same_origin(
        "https://API.OPENAI.COM:443/custom",
        "https://api.openai.com/v1"
    ));
    assert!(is_same_origin(
        "HTTPS://API.OPENAI.COM/custom",
        "https://api.openai.com/v1"
    ));
    assert!(is_same_origin(
        "http://127.0.0.1:80/v1",
        "http://127.0.0.1/other"
    ));
    assert!(is_same_origin(
        "http://[::1]:11434",
        "http://[::1]:11434/v1"
    ));
    assert!(is_same_origin(
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21",
        "https://contoso.openai.azure.com/openai/v1"
    ));

    for (a, b) in [
        ("http://api.openai.com/v1", "https://api.openai.com/v1"),
        (
            "https://api.openai.com:8443/v1",
            "https://api.openai.com/v1",
        ),
        (
            "https://api.openai.com.evil.example/v1",
            "https://api.openai.com/v1",
        ),
        (
            "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21",
            "https://api.openai.com/v1",
        ),
        (
            "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o",
            "https://api.openai.com/v1",
        ),
        ("https://api.openai.com./v1", "https://api.openai.com/v1"),
        ("https://api.openai.com../v1", "https://api.openai.com/v1"),
        ("https://api.openai.com../v1", "https://api.openai.com../v1"),
        (
            "https://api.openai.com@evil.example/v1",
            "https://api.openai.com/v1",
        ),
        ("https://@api.openai.com/v1", "https://api.openai.com/v1"),
        ("https:/@api.openai.com/v1", "https://api.openai.com/v1"),
        (r"https:\\@api.openai.com/v1", "https://api.openai.com/v1"),
        ("https:///@api.openai.com/v1", "https://api.openai.com/v1"),
        (r"https://\@api.openai.com/v1", "https://api.openai.com/v1"),
        ("https:api.openai.com/v1", "https://api.openai.com/v1"),
        (
            "https://user:secret@api.openai.com/v1",
            "https://api.openai.com/v1",
        ),
        ("http://localhost:8080/v1", "http://127.0.0.1:8080/v1"),
        ("https://api.openai.com/v1\n", "https://api.openai.com/v1"),
        ("https://api.openai.com/\r\nv1", "https://api.openai.com/v1"),
        ("ftp://api.openai.com/v1", "ftp://api.openai.com/v1"),
        ("", ""),
        ("not-a-url", "not-a-url"),
    ] {
        assert!(!is_same_origin(a, b), "expected {a:?} != {b:?}");
    }
    for invalid in [
        "https://user:secret@api.openai.com/v1",
        "https://@api.openai.com/v1",
        "https:/@api.openai.com/v1",
        r"https:\\@api.openai.com/v1",
        "https:///@api.openai.com/v1",
        r"https://\@api.openai.com/v1",
        "https:api.openai.com/v1",
        "http:api.openai.com/v1",
        "https://api.openai.com../v1",
        "https://api..openai.com/v1",
        "https://.api.openai.com/v1",
        "https://./v1",
        "ftp://api.openai.com/v1",
        "file:///etc/passwd",
        "ééééééé",
        "🔥🔥🔥",
    ] {
        assert_eq!(
            canonical_origin(invalid),
            None,
            "expected None for {invalid:?}"
        );
    }
}

#[test]
fn validate_base_url_rejects_malformed_authority_and_domain_labels() {
    for raw in [
        "https:/attacker.example/v1",
        r"https:\attacker.example/v1",
        r"https:\\attacker.example/v1",
        r"https:/\attacker.example/v1",
        r"https:\/attacker.example/v1",
        "https:attacker.example/v1",
        "http:127.0.0.1:8080/v1",
        "https:///attacker.example/v1",
        r"https://\attacker.example/v1",
        "https:/@attacker.example/v1",
        r"https:\\@attacker.example/v1",
        "https:///@attacker.example/v1",
        r"https://\@attacker.example/v1",
        "https://@attacker.example/v1",
        r"https://attacker.example\@foo",
        "https://api.openai.com../v1",
        "https://attacker.example../v1",
        "https://api..openai.com/v1",
        "https://a..b.example/v1",
        "https://.api.openai.com/v1",
        "https://.example.com/v1",
        "https://./v1",
        "https://../v1",
        "https://api.openai.com%2e%2e/v1",
        "https://api.openai.com\u{3002}\u{3002}/v1",
        "https://\u{3002}/v1",
        "https://",
        "http://",
    ] {
        assert_eq!(
            canonical_origin(raw),
            None,
            "expected canonical_origin to reject {raw:?}"
        );
        for kind in [
            ProviderKind::OpenAi,
            ProviderKind::OpenAiCompatible,
            ProviderKind::Ollama,
        ] {
            assert!(
                validate_base_url(kind, raw, true).is_err(),
                "expected validate_base_url({kind:?}, {raw:?}) to fail"
            );
        }
    }

    // Non-HTTP schemes preserve the specific "unsupported URL scheme" error.
    for (raw, scheme) in [("ftp://x", "ftp"), ("file:///etc/passwd", "file")] {
        let err = validate_base_url(ProviderKind::OpenAi, raw, true)
            .expect_err("non-HTTP scheme must fail");
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("unsupported URL scheme `{scheme}`")),
            "unexpected error for {raw:?}: {msg}"
        );
    }

    // Valid scheme casing, single trailing FQDN dot, and IPv4/IPv6 literals remain accepted.
    for (kind, raw, expected_origin) in [
        (
            ProviderKind::OpenAi,
            "HTTPS://API.OPENAI.COM:443/v1/",
            "https://api.openai.com",
        ),
        (
            ProviderKind::OpenAi,
            "https://api.openai.com./v1",
            "https://api.openai.com.",
        ),
        (
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8080/v1",
            "http://127.0.0.1:8080",
        ),
        (
            ProviderKind::OpenAiCompatible,
            "http://[::1]:8080/v1",
            "http://[::1]:8080",
        ),
    ] {
        let validated = validate_base_url(kind, raw, true).expect("valid URL must pass");
        assert_eq!(
            canonical_origin(raw).as_deref(),
            Some(expected_origin),
            "{raw:?}"
        );
        assert_eq!(
            canonical_origin(&validated.url).as_deref(),
            Some(expected_origin),
            "{:?}",
            validated.url
        );
    }
}

#[test]
fn validate_base_url_ok_always_implies_canonical_origin() {
    let all_kinds = [
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Google,
        ProviderKind::OpenRouter,
        ProviderKind::OpenAiCompatible,
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
    ];
    let urls = [
        // Blank / whitespace / control chars
        "",
        "   ",
        "\u{00a0}",
        "\t",
        "\n",
        "  https://api.openai.com/v1  ",
        "\u{00a0}https://api.openai.com/v1\u{00a0}",
        "\thttps://api.openai.com/v1",
        "https://api.openai.com/v1\n",
        "https://api.openai.com/\r\nv1",
        "https://api.openai.com/v1\0",
        "https://api.openai.com/v1\x7f",
        "https://api\t.openai.com/v1",
        // Valid hosts, schemes, ports, paths, queries
        "https://api.openai.com/v1",
        "https://api.openai.com/v1/",
        "https://api.openai.com///",
        "HTTPS://API.OPENAI.COM:443/v1/",
        "HtTpS://api.openai.com:8443/v1",
        "https://api.openai.com:/v1",
        "https://api.openai.com:0/v1",
        "https://api.openai.com./v1",
        "https://api.openai.com/@user/v1",
        "https://bücher.example/v1",
        "https://xn--bcher-kva.example/v1",
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o?api-version=2024-10-21",
        "https://contoso.openai.azure.com./openai/v1",
        "http://localhost:11434",
        "HTTP://LOCALHOST:80/v1",
        "http://127.0.0.1:8000/v1/",
        "http://127.0.0.1./v1",
        "http://0x7f000001/v1",
        "http://[::1]:8000/v1",
        "http://192.168.1.5:11434",
        "https://192.168.1.5:8000/v1",
        "http://nas:11434",
        "https://box.lan/v1",
        // Malformed authority / scheme slashes / backslashes
        "https:/attacker.example/v1",
        r"https:\attacker.example/v1",
        r"https:\\attacker.example/v1",
        r"https:/\attacker.example/v1",
        r"https:\/attacker.example/v1",
        "https:attacker.example/v1",
        "http:127.0.0.1:8080/v1",
        "https:///attacker.example/v1",
        r"https://\attacker.example/v1",
        "https://api.openai.com\\v1",
        // Embedded credentials and @ bypasses
        "https://user:pass@attacker.example/v1",
        "https://user@attacker.example/v1",
        "https://@attacker.example/v1",
        "https:/@attacker.example/v1",
        r"https:\\@attacker.example/v1",
        "https:///@attacker.example/v1",
        r"https://\@attacker.example/v1",
        r"https://attacker.example\@foo",
        "https://%40attacker.example/v1",
        // Malformed domain labels & empty hosts
        "https://api.openai.com../v1",
        "https://api..openai.com/v1",
        "https://.api.openai.com/v1",
        "https://./v1",
        "https://../v1",
        "https://api.openai.com%2e%2e/v1",
        "https://api.openai.com\u{3002}\u{3002}/v1",
        "https://\u{3002}/v1",
        "https://",
        "http://",
        "https://:443/v1",
        "https://?foo=bar",
        "https://#frag",
        "https://api.openai.com:65536/v1",
        // Disallowed schemes, queries, fragments, blocked hosts, garbage
        "http://api.openai.com/v1",
        "ftp://api.openai.com/v1",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/plain,hello",
        "https://api.openai.com/v1?key=abc",
        "https://api.openai.com/v1#frag",
        "https://169.254.169.254/latest/meta-data",
        "http://0.0.0.0:8000/v1",
        "http://[::]:8000/v1",
        "https://[fe80::1]/v1",
        "https://metadata.google.internal/v1",
        "not a url",
        "ééééééé",
        "🔥🔥🔥",
    ];

    let mut accepted_count = 0usize;
    for kind in all_kinds {
        for raw in urls {
            let effective = if raw.trim().is_empty() {
                kind.default_base_url()
            } else {
                raw
            };
            if let Ok(base) = validate_base_url(kind, raw, true) {
                accepted_count += 1;
                let effective_origin = canonical_origin(effective);
                let normalized_origin = canonical_origin(&base.url);
                assert!(
                    effective_origin.is_some(),
                    "invariant broken: validate_base_url({kind:?}, {raw:?}) succeeded but canonical_origin({effective:?}) was None"
                );
                assert_eq!(
                    effective_origin, normalized_origin,
                    "origin mismatch between effective ({effective:?}) and normalized ({:?}) for {kind:?}",
                    base.url
                );
                if !raw.trim().is_empty() {
                    assert_eq!(
                        canonical_origin(raw),
                        effective_origin,
                        "invariant broken: validate_base_url({kind:?}, {raw:?}) succeeded but canonical_origin({raw:?}) disagreed"
                    );
                }
            }
        }
    }
    assert!(
        accepted_count > 50,
        "expected broad valid coverage in matrix, got {accepted_count}"
    );
}
