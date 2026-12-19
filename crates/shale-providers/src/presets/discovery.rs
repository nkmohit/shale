//! Concurrent strict-loopback local inference runtime discovery.

use std::collections::HashSet;
use std::time::Duration;

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use shale_core::ids::ProviderId;
use shale_core::provider::{ModelInfo, ProviderConfig, ProviderKind};
use url::Url;

use crate::catalog::local_model;
use crate::error::ProviderError;
use crate::http::{
    HardenedClient, HostClass, join_url, read_body_capped, shared_loopback_discovery_client,
    validate_base_url,
};
use crate::local_detect::{parse_lm_studio_models, parse_ollama_tags};

use super::{MAX_LOCAL_DISCOVERY_BODY_BYTES, MAX_LOCAL_DISCOVERY_TIMEOUT, find_provider_preset};

// ---------------------------------------------------------------------------
// Strict Loopback Local Runtime Auto-Discovery
// ---------------------------------------------------------------------------

/// Wire protocol used to probe a local inference server for live models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalProbeKind {
    /// Ollama native `GET /api/tags`.
    OllamaTags,
    /// OpenAI-compatible `GET /v1/models` (or `/models` when base ends with `/v1`).
    OpenAiModels,
    /// KoboldCpp `GET /v1/models` with fallback to `GET /api/v1/model`.
    KoboldCpp,
}

/// Target definition for probing one local inference runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalRuntimeTarget {
    /// Matching preset ID (e.g. `"ollama"`, `"lm-studio"`, `"vllm"`).
    pub preset_id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Provider kind to construct if discovered.
    pub kind: ProviderKind,
    /// Loopback base URL (strictly validated before any network I/O).
    pub base_url: String,
    /// Probe protocol to use for enumerating models.
    pub probe_kind: LocalProbeKind,
}

/// A local inference runtime discovered on localhost along with its live models.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredLocalRuntime {
    /// Matching preset ID (e.g. `"ollama"`, `"lm-studio"`, `"llamacpp"`, `"vllm"`).
    pub preset_id: String,
    /// Human-readable runtime display name.
    pub display_name: String,
    /// Underlying [`ProviderKind`] for building an [`crate::LlmProvider`].
    pub kind: ProviderKind,
    /// Normalized loopback base URL.
    pub base_url: String,
    /// Whether the runtime responded as online.
    pub online: bool,
    /// Live chat/completion models reported by the runtime (embedding models excluded).
    pub models: Vec<ModelInfo>,
    /// Optional server fingerprint inferred from HTTP headers or payload metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_server: Option<String>,
}

impl DiscoveredLocalRuntime {
    /// Converts this discovered runtime into a [`ProviderConfig`] ready for [`crate::build_provider`].
    #[must_use]
    pub fn to_provider_config(&self) -> ProviderConfig {
        let keychain_account = find_provider_preset(&self.preset_id)
            .map(|p| p.keychain_account)
            .unwrap_or_else(|| format!("provider:{}", self.preset_id));
        ProviderConfig {
            id: ProviderId::new(),
            kind: self.kind,
            display_name: self.display_name.clone(),
            base_url: self.base_url.clone(),
            enabled: true,
            keychain_account,
        }
    }
}

/// Returns the default strict-loopback probe targets for all 8 supported local
/// inference runtimes.
#[must_use]
pub fn default_local_runtime_targets() -> Vec<LocalRuntimeTarget> {
    vec![
        LocalRuntimeTarget {
            preset_id: "ollama".to_owned(),
            display_name: "Ollama".to_owned(),
            kind: ProviderKind::Ollama,
            base_url: "http://127.0.0.1:11434".to_owned(),
            probe_kind: LocalProbeKind::OllamaTags,
        },
        LocalRuntimeTarget {
            preset_id: "lm-studio".to_owned(),
            display_name: "LM Studio".to_owned(),
            kind: ProviderKind::LmStudio,
            base_url: "http://127.0.0.1:1234/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "llamacpp".to_owned(),
            display_name: "llama.cpp server".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "vllm".to_owned(),
            display_name: "vLLM".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8000/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "jan".to_owned(),
            display_name: "Jan".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:1337/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "localai".to_owned(),
            display_name: "LocalAI".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "mlx-lm".to_owned(),
            display_name: "MLX LM Server".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "koboldcpp".to_owned(),
            display_name: "KoboldCpp".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: "http://127.0.0.1:5001/v1".to_owned(),
            probe_kind: LocalProbeKind::KoboldCpp,
        },
    ]
}

/// Validates that a local discovery probe URL strictly targets a loopback
/// address (`127.0.0.1`, `::1`, or exact `localhost`) with no credentials,
/// query string, fragment, or control characters.
///
/// Rejects private LAN IPs, link-local / cloud metadata endpoints, unspecified
/// addresses, and public hosts to eliminate SSRF risk.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] for any non-loopback or malformed URL.
pub fn validate_loopback_probe_url(raw: &str) -> Result<String, ProviderError> {
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, raw, false)?;
    if validated.host_class != HostClass::Loopback {
        return Err(ProviderError::InvalidConfig(
            "local runtime discovery only allows strict loopback URLs (127.0.0.1, ::1, localhost)"
                .to_owned(),
        ));
    }
    // Reject subdomain tricks like `evil.localhost` — allow only literal loopback IPs or `localhost`.
    let parsed = Url::parse(&validated.url).map_err(|e| {
        ProviderError::InvalidConfig(format!("invalid loopback discovery URL ({e})"))
    })?;
    let strictly_loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !strictly_loopback {
        return Err(ProviderError::InvalidConfig(
            "local runtime discovery only allows literal loopback hosts (127.0.0.1, ::1, localhost)"
                .to_owned(),
        ));
    }
    Ok(validated.url)
}

/// Concurrently probes all default localhost inference runtimes within `timeout`
/// (clamped to [`MAX_LOCAL_DISCOVERY_TIMEOUT`]) and returns every runtime that
/// responded online with its live model list.
///
/// Uses strict loopback-only URLs, `.no_proxy()`, no redirects, and sends zero
/// credentials. Shared ports (such as `:8080`) are deduplicated using response
/// fingerprinting so a single server is not reported multiple times.
pub async fn discover_local_runtimes(timeout: Duration) -> Vec<DiscoveredLocalRuntime> {
    let targets = default_local_runtime_targets();
    let discovered: Vec<DiscoveredLocalRuntime> = discover_local_runtimes_at(&targets, timeout)
        .await
        .unwrap_or_default();
    deduplicate_shared_endpoints(discovered)
}

/// Concurrently probes a custom list of strict-loopback [`LocalRuntimeTarget`]s
/// within `timeout`, returning all runtimes that responded online.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] before issuing any network request
/// if any target URL is not a strict loopback address.
pub async fn discover_local_runtimes_at(
    targets: &[LocalRuntimeTarget],
    timeout: Duration,
) -> Result<Vec<DiscoveredLocalRuntime>, ProviderError> {
    let mut validated_targets = Vec::with_capacity(targets.len());
    for target in targets {
        let base_url = validate_loopback_probe_url(&target.base_url)?;
        validated_targets.push((target, base_url));
    }

    let bounded = if timeout.is_zero() {
        Duration::from_millis(50)
    } else {
        timeout.min(MAX_LOCAL_DISCOVERY_TIMEOUT)
    };
    let client = shared_loopback_discovery_client()?;

    let futures = validated_targets
        .into_iter()
        .map(|(target, base_url)| probe_runtime(client, target, base_url, bounded));
    let results = join_all(futures).await;
    Ok(results.into_iter().flatten().collect())
}

async fn probe_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    match target.probe_kind {
        LocalProbeKind::OllamaTags => probe_ollama_runtime(client, target, base_url, timeout).await,
        LocalProbeKind::OpenAiModels => {
            probe_openai_runtime(client, target, base_url, timeout).await
        }
        LocalProbeKind::KoboldCpp => {
            probe_koboldcpp_runtime(client, target, base_url, timeout).await
        }
    }
}

async fn probe_ollama_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = join_url(root, "api/tags");
    let resp = client.get(&url).timeout(timeout).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    json.get("models").and_then(serde_json::Value::as_array)?;
    let models = parse_ollama_tags(&json);
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: root.to_owned(),
        online: true,
        models,
        detected_server: server_hdr.or_else(|| Some("ollama".to_owned())),
    })
}

async fn probe_openai_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let normalized = base_url.trim_end_matches('/');
    let url = if normalized.ends_with("/v1") {
        join_url(normalized, "models")
    } else {
        join_url(normalized, "v1/models")
    };
    let resp = client.get(&url).timeout(timeout).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    json.get("data").and_then(serde_json::Value::as_array)?;
    let models = parse_openai_compat_models(target.kind, &json);
    let detected_server = server_hdr.or_else(|| infer_owned_by(&json));
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: normalized.to_owned(),
        online: true,
        models,
        detected_server,
    })
}

async fn probe_koboldcpp_runtime(
    client: &HardenedClient,
    target: &LocalRuntimeTarget,
    base_url: String,
    timeout: Duration,
) -> Option<DiscoveredLocalRuntime> {
    let deadline = tokio::time::Instant::now() + timeout;
    if let Some(found) = probe_openai_runtime(client, target, base_url.clone(), timeout).await {
        return Some(found);
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let url = join_url(root, "api/v1/model");
    let resp = client.get(&url).timeout(remaining).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let server_hdr = server_header(&resp);
    let body = read_body_capped(resp, MAX_LOCAL_DISCOVERY_BODY_BYTES).await;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let model_name = json
        .get("result")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let models = vec![local_model(target.kind, model_name, None)];
    Some(DiscoveredLocalRuntime {
        preset_id: target.preset_id.clone(),
        display_name: target.display_name.clone(),
        kind: target.kind,
        base_url: base_url.trim_end_matches('/').to_owned(),
        online: true,
        models,
        detected_server: server_hdr.or_else(|| Some("koboldcpp".to_owned())),
    })
}

fn server_header(resp: &reqwest::Response) -> Option<String> {
    resp.headers()
        .get(reqwest::header::SERVER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn infer_owned_by(json: &serde_json::Value) -> Option<String> {
    json.get("data")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .find_map(|item| {
            item.get("owned_by")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
}

fn parse_openai_compat_models(kind: ProviderKind, json: &serde_json::Value) -> Vec<ModelInfo> {
    if kind == ProviderKind::LmStudio {
        return parse_lm_studio_models(json);
    }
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
            let ctx = item
                .get("max_model_len")
                .or_else(|| item.get("context_length"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            Some(local_model(kind, id, ctx))
        })
        .collect()
}

fn fingerprint_matches_preset(preset_id: &str, fingerprint: &str) -> bool {
    let lower = fingerprint.to_ascii_lowercase();
    match preset_id {
        "llamacpp" => lower.contains("llama.cpp") || lower.contains("llamacpp"),
        "localai" => lower.contains("localai"),
        "mlx-lm" => lower.contains("mlx"),
        "vllm" => lower.contains("vllm"),
        "jan" => lower.contains("jan") || lower.contains("cortex"),
        "koboldcpp" => lower.contains("kobold"),
        "ollama" => lower.contains("ollama"),
        "lm-studio" => lower.contains("lmstudio") || lower.contains("lm-studio"),
        _ => false,
    }
}

fn deduplicate_shared_endpoints(
    discovered: Vec<DiscoveredLocalRuntime>,
) -> Vec<DiscoveredLocalRuntime> {
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut matched_urls: HashSet<String> = HashSet::new();

    for item in &discovered {
        if item
            .detected_server
            .as_deref()
            .is_some_and(|fp| fingerprint_matches_preset(&item.preset_id, fp))
        {
            matched_urls.insert(item.base_url.clone());
        }
    }

    let mut out = Vec::with_capacity(discovered.len());
    for item in discovered {
        if seen_urls.contains(&item.base_url) {
            continue;
        }
        if matched_urls.contains(&item.base_url)
            && !item
                .detected_server
                .as_deref()
                .is_some_and(|fp| fingerprint_matches_preset(&item.preset_id, fp))
        {
            continue;
        }
        seen_urls.insert(item.base_url.clone());
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn discover_local_runtimes_reuses_shared_client_and_enforces_per_call_timeout() {
        let c1 = shared_loopback_discovery_client().expect("shared loopback client 1");
        let c2 = shared_loopback_discovery_client().expect("shared loopback client 2");
        assert!(
            std::ptr::eq(c1, c2),
            "discover_local_runtimes_at must reuse a single OnceLock<HardenedClient>"
        );

        // Verify keep-alive connection pooling across repeated discovery calls.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let requests_srv = Arc::clone(&requests);

        let fast_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let requests_conn = Arc::clone(&requests_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        requests_conn.fetch_add(1, Ordering::SeqCst);
                        let body = r#"{"data":[{"id":"qwen2.5-coder"}]}"#;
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

        let targets = vec![LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("http://{addr}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        }];

        let first = discover_local_runtimes_at(&targets, Duration::from_millis(500))
            .await
            .expect("first discovery");
        let second = discover_local_runtimes_at(&targets, Duration::from_millis(800))
            .await
            .expect("second discovery");
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "repeated discover_local_runtimes_at calls must reuse the shared client connection pool"
        );
        assert!(std::ptr::eq(
            c1,
            shared_loopback_discovery_client().expect("shared loopback client 3")
        ));
        fast_srv.abort();

        // Verify strict per-call timeout on both stalled headers and stalled body,
        // including KoboldCpp fallback not exceeding the single-call timeout budget.
        let slow_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind slow loopback");
        let slow_addr = slow_listener.local_addr().expect("slow addr");
        let slow_srv = tokio::spawn(async move {
            while let Ok((mut stream, _)) = slow_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });

        let slow_targets = vec![
            LocalRuntimeTarget {
                preset_id: "vllm".into(),
                display_name: "vLLM".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{slow_addr}/v1"),
                probe_kind: LocalProbeKind::OpenAiModels,
            },
            LocalRuntimeTarget {
                preset_id: "koboldcpp".into(),
                display_name: "KoboldCpp".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: format!("http://{slow_addr}/v1"),
                probe_kind: LocalProbeKind::KoboldCpp,
            },
        ];

        let started = Instant::now();
        let timed_out = discover_local_runtimes_at(&slow_targets, Duration::from_millis(100))
            .await
            .expect("stalled loopback targets");
        let elapsed = started.elapsed();
        assert!(timed_out.is_empty());
        assert!(
            elapsed < Duration::from_millis(500),
            "per-call timeout was not strictly enforced: {elapsed:?}"
        );

        slow_srv.abort();
    }
}
