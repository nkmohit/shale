//! Non-blocking concurrent auto-detection of local LLM servers.
//!
//! Probes Ollama (`http://127.0.0.1:11434/api/tags`) and LM Studio
//! (`http://127.0.0.1:1234/v1/models`) concurrently via `tokio::join!` with a
//! tight 300 ms timeout and `.no_proxy()`. Uses literal `127.0.0.1` to avoid
//! IPv6 `::1` resolution stalls on systems where local servers bind IPv4 only.
//! Any connection error or timeout silently reports the server as offline.

use std::time::Duration;

use shale_core::provider::{ModelInfo, ProviderKind};

use crate::catalog::local_model;
use crate::http::{
    DnsPolicy, HardenedClient, HostClass, HttpSendError, MAX_JSON_BODY_BYTES, build_client,
    join_url, read_body_capped, validate_base_url,
};

/// Default timeout for local server discovery probes.
pub const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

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
/// 300 ms timeout and proxy bypass. Never sends any `Authorization` header.
pub async fn detect_local_servers() -> LocalDetectionReport {
    detect_local_servers_at(OLLAMA_PROBE_BASE, LM_STUDIO_PROBE_BASE, LOCAL_PROBE_TIMEOUT).await
}

/// Concurrently probes custom Ollama and LM Studio base URLs with `timeout`.
pub async fn detect_local_servers_at(
    ollama_base: &str,
    lm_studio_base: &str,
    timeout: Duration,
) -> LocalDetectionReport {
    let client = match build_client(true, Some(timeout), timeout, DnsPolicy::LocalNetwork) {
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
        probe_ollama(&client, ollama_base),
        probe_lm_studio(&client, lm_studio_base),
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

async fn probe_ollama(client: &HardenedClient, base_url: &str) -> LocalServerProbe {
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    if !is_valid_local_probe_base(ProviderKind::Ollama, base_url) {
        tracing::debug!("ollama probe rejected non-local or blocked base URL");
        return offline(ProviderKind::Ollama, root);
    }
    let url = join_url(root, "api/tags");
    let resp = match client.get(&url).send().await {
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

async fn probe_lm_studio(client: &HardenedClient, base_url: &str) -> LocalServerProbe {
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
    let resp = match client.get(&url).send().await {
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
