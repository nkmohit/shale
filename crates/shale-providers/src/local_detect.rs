//! Non-blocking concurrent auto-detection of local LLM servers.
//!
//! Probes Ollama (`http://127.0.0.1:11434/api/tags`) and LM Studio
//! (`http://127.0.0.1:1234/v1/models`) concurrently via `tokio::join!` with a
//! tight 300 ms timeout and `.no_proxy()`. Uses literal `127.0.0.1` to avoid
//! IPv6 `::1` resolution stalls on systems where local servers bind IPv4 only.
//! Any connection error or timeout silently reports the server as offline.

use std::collections::HashMap;
use std::time::Duration;

use futures::StreamExt as _;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use shale_core::provider::{ModelInfo, ProviderKind};
use tokio::time::Instant;

use crate::catalog::local_model;
use crate::http::{
    HardenedClient, HardenedRequest, HostClass, HttpSendError, MAX_JSON_BODY_BYTES, join_url,
    read_body_capped, shared_local_network_discovery_client, validate_base_url,
};

/// Default timeout for local server discovery probes.
pub const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// Total time allowed for reading model capabilities after the models were listed. Models not
/// answered for in time keep the capabilities guessed from their name.
pub(crate) const MODEL_CAPABILITY_TIMEOUT: Duration = Duration::from_secs(2);

/// Concurrent Ollama `POST /api/show` requests. Ollama reports capabilities one model at a time.
const MAX_CONCURRENT_SHOW_REQUESTS: usize = 8;

/// Default IPv4 loopback base URL probed for Ollama.
pub const OLLAMA_PROBE_BASE: &str = "http://127.0.0.1:11434";

/// Default IPv4 loopback base URL probed for LM Studio.
pub const LM_STUDIO_PROBE_BASE: &str = "http://127.0.0.1:1234/v1";

/// Result of probing one local server.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalServerProbe {
    pub kind: ProviderKind,
    pub base_url: String,
    pub online: bool,
    pub models: Vec<ModelInfo>,
}

/// Combined result of probing all known local inference servers.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalDetectionReport {
    pub ollama: LocalServerProbe,
    pub lm_studio: LocalServerProbe,
}

impl LocalDetectionReport {
    /// Iterates over probes for servers that responded as online.
    pub fn online_servers(&self) -> impl Iterator<Item = &LocalServerProbe> {
        [&self.ollama, &self.lm_studio]
            .into_iter()
            .filter(|p| p.online)
    }
}

/// Concurrently probes default local Ollama and LM Studio endpoints with a
/// 300 ms timeout and proxy bypass, then reads the capabilities of the models it found.
/// Never sends any `Authorization` header.
///
/// Most computers run neither server. A plain TCP connect finds that out without
/// building the HTTP client, which would stay in memory until the app quits.
pub async fn detect_local_servers() -> LocalDetectionReport {
    let (ollama_listens, lm_studio_listens) = tokio::join!(
        accepts_tcp(OLLAMA_PROBE_BASE, LOCAL_PROBE_TIMEOUT),
        accepts_tcp(LM_STUDIO_PROBE_BASE, LOCAL_PROBE_TIMEOUT),
    );
    if !ollama_listens && !lm_studio_listens {
        return LocalDetectionReport {
            ollama: offline(ProviderKind::Ollama, OLLAMA_PROBE_BASE),
            lm_studio: offline(ProviderKind::LmStudio, LM_STUDIO_PROBE_BASE),
        };
    }
    let mut report =
        detect_local_servers_at(OLLAMA_PROBE_BASE, LM_STUDIO_PROBE_BASE, LOCAL_PROBE_TIMEOUT).await;
    if let Ok(client) = shared_local_network_discovery_client() {
        let no_headers = HeaderMap::new();
        let LocalDetectionReport { ollama, lm_studio } = &mut report;
        tokio::join!(
            load_probe_capabilities(client, ollama, &no_headers),
            load_probe_capabilities(client, lm_studio, &no_headers),
        );
    }
    report
}

async fn load_probe_capabilities(
    client: &HardenedClient,
    probe: &mut LocalServerProbe,
    headers: &HeaderMap,
) {
    load_model_capabilities(
        client,
        probe.kind,
        &probe.base_url,
        headers,
        &mut probe.models,
        MODEL_CAPABILITY_TIMEOUT,
    )
    .await;
}

/// Whether something accepts TCP connections at the host and port of `base_url`.
async fn accepts_tcp(base_url: &str, timeout: Duration) -> bool {
    let Ok(url) = url::Url::parse(base_url) else {
        return false;
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return false;
    };
    let connect = tokio::net::TcpStream::connect((host, port));
    matches!(tokio::time::timeout(timeout, connect).await, Ok(Ok(_)))
}

/// Concurrently probes custom Ollama and LM Studio base URLs with `timeout`.
pub async fn detect_local_servers_at(
    ollama_base: &str,
    lm_studio_base: &str,
    timeout: Duration,
) -> LocalDetectionReport {
    let client = match shared_local_network_discovery_client() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, "local probe client build failed");
            return LocalDetectionReport {
                ollama: offline(ProviderKind::Ollama, ollama_base),
                lm_studio: offline(ProviderKind::LmStudio, lm_studio_base),
            };
        }
    };
    let (ollama, lm_studio) = tokio::join!(
        probe_ollama(client, ollama_base, timeout),
        probe_lm_studio(client, lm_studio_base, timeout),
    );
    LocalDetectionReport { ollama, lm_studio }
}

fn probe_error(err: HttpSendError) -> String {
    match err {
        HttpSendError::Preflight(err) => err.to_string(),
        HttpSendError::Transport(err) => err.without_url().to_string(),
    }
}

fn offline(kind: ProviderKind, base_url: &str) -> LocalServerProbe {
    LocalServerProbe {
        kind,
        base_url: base_url.trim_end_matches('/').to_owned(),
        online: false,
        models: Vec::new(),
    }
}

fn is_valid_local_probe_base(kind: ProviderKind, base_url: &str) -> bool {
    if base_url.trim().is_empty() {
        return false;
    }
    matches!(
        validate_base_url(kind, base_url, false),
        Ok(validated)
            if matches!(validated.host_class, HostClass::Loopback | HostClass::Private)
    )
}

async fn probe_ollama(
    client: &HardenedClient,
    base_url: &str,
    timeout: Duration,
) -> LocalServerProbe {
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    if !is_valid_local_probe_base(ProviderKind::Ollama, base_url) {
        tracing::debug!("ollama probe rejected non-local or blocked base URL");
        return offline(ProviderKind::Ollama, root);
    }
    let url = join_url(root, "api/tags");
    let resp = match client.get(&url).timeout(timeout).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            tracing::debug!(status = %r.status(), "ollama probe returned non-2xx");
            return offline(ProviderKind::Ollama, root);
        }
        Err(err) => {
            tracing::debug!(error = %probe_error(err), "ollama offline");
            return offline(ProviderKind::Ollama, root);
        }
    };
    let body = read_body_capped(resp, MAX_JSON_BODY_BYTES).await;
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) else {
        tracing::debug!("ollama probe returned non-JSON body");
        return offline(ProviderKind::Ollama, root);
    };
    let models = parse_ollama_tags(&json);
    LocalServerProbe {
        kind: ProviderKind::Ollama,
        base_url: root.to_owned(),
        online: true,
        models,
    }
}

async fn probe_lm_studio(
    client: &HardenedClient,
    base_url: &str,
    timeout: Duration,
) -> LocalServerProbe {
    let normalized = base_url.trim_end_matches('/');
    if !is_valid_local_probe_base(ProviderKind::LmStudio, base_url) {
        tracing::debug!("lm studio probe rejected non-local or blocked base URL");
        return offline(ProviderKind::LmStudio, normalized);
    }
    let url = if normalized.ends_with("/v1") {
        join_url(normalized, "models")
    } else {
        join_url(normalized, "v1/models")
    };
    let resp = match client.get(&url).timeout(timeout).send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            tracing::debug!(status = %r.status(), "lm studio probe returned non-2xx");
            return offline(ProviderKind::LmStudio, normalized);
        }
        Err(err) => {
            tracing::debug!(error = %probe_error(err), "lm studio offline");
            return offline(ProviderKind::LmStudio, normalized);
        }
    };
    let body = read_body_capped(resp, MAX_JSON_BODY_BYTES).await;
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) else {
        tracing::debug!("lm studio probe returned non-JSON body");
        return offline(ProviderKind::LmStudio, normalized);
    };
    let models = parse_lm_studio_models(&json);
    LocalServerProbe {
        kind: ProviderKind::LmStudio,
        base_url: normalized.to_owned(),
        online: true,
        models,
    }
}

/// Capabilities reported by a local server. `None` keeps the value guessed from the model name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ReportedCapabilities {
    tools: Option<bool>,
    vision: Option<bool>,
    reasoning: Option<bool>,
}

impl ReportedCapabilities {
    fn apply_to(self, model: &mut ModelInfo) {
        if let Some(tools) = self.tools {
            model.supports_tools = tools;
        }
        if let Some(vision) = self.vision {
            model.supports_vision = Some(vision);
        }
        if let Some(reasoning) = self.reasoning {
            model.supports_reasoning = reasoning;
        }
    }
}

/// Replaces the capabilities guessed from model names with those the local server reports:
/// Ollama through `POST /api/show`, LM Studio through `GET /api/v0/models`.
///
/// Best effort: a server that is too old, too slow or failing leaves the guesses in place.
/// `base_url` must already be validated by the caller.
pub(crate) async fn load_model_capabilities(
    client: &HardenedClient,
    kind: ProviderKind,
    base_url: &str,
    headers: &HeaderMap,
    models: &mut [ModelInfo],
    timeout: Duration,
) {
    if models.is_empty() || timeout.is_zero() {
        return;
    }
    let deadline = Instant::now() + timeout;
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    match kind {
        ProviderKind::Ollama => {
            let url = join_url(root, "api/show");
            let requests: Vec<_> = models
                .iter_mut()
                .map(|model| {
                    let request = client
                        .post(&url)
                        .headers(headers.clone())
                        .json(&json!({ "model": model.id }));
                    async move {
                        let answer = fetch_capability_json(request, deadline).await;
                        (model, answer)
                    }
                })
                .collect();
            let mut answers =
                futures::stream::iter(requests).buffer_unordered(MAX_CONCURRENT_SHOW_REQUESTS);
            while let Some((model, answer)) = answers.next().await {
                if let Some(answer) = answer {
                    ollama_capabilities(&answer).apply_to(model);
                }
            }
        }
        ProviderKind::LmStudio => {
            let request = client
                .get(join_url(root, "api/v0/models"))
                .headers(headers.clone());
            let Some(answer) = fetch_capability_json(request, deadline).await else {
                return;
            };
            let by_id = lm_studio_capabilities(&answer);
            for model in models {
                if let Some(capabilities) = by_id.get(model.id.as_str()) {
                    capabilities.apply_to(model);
                }
            }
        }
        _ => {}
    }
}

async fn fetch_capability_json(request: HardenedRequest, deadline: Instant) -> Option<Value> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let response = match request.timeout(remaining).send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            tracing::debug!(status = %response.status(), "model capability request refused");
            return None;
        }
        Err(err) => {
            tracing::debug!(error = %probe_error(err), "model capability request failed");
            return None;
        }
    };
    let body = read_body_capped(response, MAX_JSON_BODY_BYTES).await;
    serde_json::from_str(&body).ok()
}

/// Reads `capabilities` from an Ollama `POST /api/show` answer, for example
/// `["completion", "tools", "vision", "thinking"]`. Old releases omit the field.
fn ollama_capabilities(json: &Value) -> ReportedCapabilities {
    let Some(names) = json.get("capabilities").and_then(Value::as_array) else {
        return ReportedCapabilities::default();
    };
    let has = |name: &str| Some(names.iter().any(|value| value.as_str() == Some(name)));
    ReportedCapabilities {
        tools: has("tools"),
        vision: has("vision"),
        reasoning: has("thinking"),
    }
}

/// Reads capabilities by model id from an LM Studio `GET /api/v0/models` answer.
///
/// Vision comes from the model `type`. The endpoint says nothing about reasoning.
///
/// `tool_use` marks models trained for tools. The others can use tools as well, through a
/// generic prompt that LM Studio adds, so a missing mark leaves tool support unknown
/// (<https://lmstudio.ai/docs/developer/openai-compat/tools>).
fn lm_studio_capabilities(json: &Value) -> HashMap<&str, ReportedCapabilities> {
    let Some(items) = json.get("data").and_then(Value::as_array) else {
        return HashMap::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim();
            let tools = item
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|name| name.as_str() == Some("tool_use")))
                .then_some(true);
            let vision = match item.get("type").and_then(Value::as_str) {
                Some("vlm") => Some(true),
                Some("llm") => Some(false),
                _ => None,
            };
            Some((
                id,
                ReportedCapabilities {
                    tools,
                    vision,
                    reasoning: None,
                },
            ))
        })
        .collect()
}

/// Parses Ollama `GET /api/tags` JSON into [`ModelInfo`] entries.
pub(crate) fn parse_ollama_tags(json: &serde_json::Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("models").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item
                .get("name")
                .or_else(|| item.get("model"))
                .and_then(serde_json::Value::as_str)?
                .trim();
            if name.is_empty() {
                return None;
            }
            let lower = name.to_ascii_lowercase();
            if lower.contains("embed") {
                return None;
            }
            Some(local_model(ProviderKind::Ollama, name, None))
        })
        .collect()
}

/// Parses LM Studio `GET /v1/models` JSON into [`ModelInfo`] entries.
pub(crate) fn parse_lm_studio_models(json: &serde_json::Value) -> Vec<ModelInfo> {
    let Some(items) = json.get("data").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(serde_json::Value::as_str)?.trim();
            if id.is_empty() || id.to_ascii_lowercase().contains("embed") {
                return None;
            }
            Some(local_model(ProviderKind::LmStudio, id, None))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::http::shared_loopback_discovery_client;

    #[tokio::test]
    async fn accepts_tcp_tells_a_listening_port_from_a_closed_one() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("addr"));
        assert!(accepts_tcp(&base_url, LOCAL_PROBE_TIMEOUT).await);

        // Bound but not listening, so no other test can take the port.
        let closed = tokio::net::TcpSocket::new_v4().expect("socket");
        closed
            .bind("127.0.0.1:0".parse().expect("address"))
            .expect("bind");
        let base_url = format!("http://{}/v1", closed.local_addr().expect("addr"));
        assert!(!accepts_tcp(&base_url, LOCAL_PROBE_TIMEOUT).await);

        // Both default addresses must parse, or no server would ever be found.
        for base_url in [OLLAMA_PROBE_BASE, LM_STUDIO_PROBE_BASE] {
            let url = url::Url::parse(base_url).expect("valid URL");
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            assert!(url.port().is_some());
        }
    }

    #[tokio::test]
    async fn detect_local_servers_reuses_shared_client_and_enforces_per_call_timeout() {
        let c1 = shared_local_network_discovery_client().expect("shared local-network client 1");
        let c2 = shared_local_network_discovery_client().expect("shared local-network client 2");
        assert!(
            std::ptr::eq(c1, c2),
            "detect_local_servers_at must reuse a single OnceLock<HardenedClient>"
        );
        let lb = shared_loopback_discovery_client().expect("shared loopback client");
        assert!(
            !std::ptr::eq(c1, lb),
            "LocalNetwork and LoopbackOnly discovery clients must not share the same instance"
        );

        // Verify keep-alive connection reuse across consecutive detect_local_servers_at calls.
        let ollama_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ollama");
        let ollama_addr = ollama_listener.local_addr().expect("ollama addr");
        let ollama_accepts = Arc::new(AtomicUsize::new(0));
        let ollama_requests = Arc::new(AtomicUsize::new(0));
        let ollama_accepts_srv = Arc::clone(&ollama_accepts);
        let ollama_requests_srv = Arc::clone(&ollama_requests);

        let ollama_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = ollama_listener.accept().await {
                ollama_accepts_srv.fetch_add(1, Ordering::SeqCst);
                let reqs = Arc::clone(&ollama_requests_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        reqs.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"models":[{"name":"llama3.2:latest"}]}"#;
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

        let lm_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind lm studio");
        let lm_addr = lm_listener.local_addr().expect("lm addr");
        let lm_accepts = Arc::new(AtomicUsize::new(0));
        let lm_requests = Arc::new(AtomicUsize::new(0));
        let lm_accepts_srv = Arc::clone(&lm_accepts);
        let lm_requests_srv = Arc::clone(&lm_requests);

        let lm_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = lm_listener.accept().await {
                lm_accepts_srv.fetch_add(1, Ordering::SeqCst);
                let reqs = Arc::clone(&lm_requests_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        reqs.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"data":[{"id":"qwen2.5-7b-instruct"}]}"#;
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

        let ollama_url = format!("http://{ollama_addr}");
        let lm_url = format!("http://{lm_addr}/v1");

        let r1 = detect_local_servers_at(&ollama_url, &lm_url, Duration::from_millis(500)).await;
        let r2 = detect_local_servers_at(&ollama_url, &lm_url, Duration::from_millis(800)).await;
        assert!(r1.ollama.online && r1.lm_studio.online);
        assert!(r2.ollama.online && r2.lm_studio.online);
        assert_eq!(ollama_requests.load(Ordering::SeqCst), 2);
        assert_eq!(lm_requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            ollama_accepts.load(Ordering::SeqCst),
            1,
            "repeated detect_local_servers_at calls must reuse keep-alive connection for Ollama"
        );
        assert_eq!(
            lm_accepts.load(Ordering::SeqCst),
            1,
            "repeated detect_local_servers_at calls must reuse keep-alive connection for LM Studio"
        );

        ollama_srv.abort();
        lm_srv.abort();

        // Verify strict per-call timeout when servers stall on headers or mid-body.
        let stall_headers = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stall headers");
        let stall_headers_addr = stall_headers.local_addr().expect("stall headers addr");
        let stall_headers_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = stall_headers.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let stall_body = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stall body");
        let stall_body_addr = stall_body.local_addr().expect("stall body addr");
        let stall_body_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = stall_body.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 512\r\n\r\n{\"data\":[")
                        .await;
                    let _ = sock.flush().await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let started = Instant::now();
        let report = detect_local_servers_at(
            &format!("http://{stall_headers_addr}"),
            &format!("http://{stall_body_addr}/v1"),
            Duration::from_millis(100),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(!report.ollama.online);
        assert!(!report.lm_studio.online);
        assert!(
            elapsed < Duration::from_millis(500),
            "detect_local_servers_at exceeded per-call timeout: {elapsed:?}"
        );

        stall_headers_srv.abort();
        stall_body_srv.abort();
    }
}
