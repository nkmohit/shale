//! OpenAI-compatible & Ollama `/v1/embeddings` HTTP client for optional
//! semantic knowledge base embeddings.
//!
//! Works with local Ollama (`http://127.0.0.1:11434/v1`), LM Studio
//! (`http://127.0.0.1:1234/v1`), vLLM, OpenAI (`https://api.openai.com/v1`),
//! and any OpenAI-compatible `/v1/embeddings` endpoint. Uses the same hardened
//! URL validation, connect-time DNS pinning, redirect blocking, and bounded
//! JSON body reading as chat providers.

use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use shale_core::provider::{ProviderKind, SecretKey};
use url::Url;

use crate::error::ProviderError;
use crate::http::{
    FallbackUrl, HardenedClient, HostClass, HttpClientPool, ReqCtx, RetryRule,
    build_provider_clients, classify_host, insert_openai_auth_header, join_url, validate_base_url,
    with_api_version, with_azure_api_version,
};

/// Maximum number of texts accepted in a single `/v1/embeddings` request.
pub const MAX_EMBEDDING_BATCH_SIZE: usize = 64;

/// Hardened HTTP client for OpenAI-compatible and Ollama `/v1/embeddings`
/// endpoints.
#[derive(Debug, Clone)]
pub struct OpenAiEmbeddingClient {
    meta: HardenedClient,
    endpoint: FallbackUrl,
    model: String,
    api_key: Option<SecretKey>,
}

#[derive(Serialize)]
struct EmbeddingRequest<'a> {
    model: &'a str,
    input: &'a [&'a str],
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingDatum>,
}

#[derive(Deserialize)]
struct EmbeddingDatum {
    index: usize,
    embedding: Vec<f32>,
}

impl OpenAiEmbeddingClient {
    /// Creates a new embedding client with a dedicated hardened HTTP client.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `endpoint_url` is malformed,
    /// points to a blocked/unsafe host or Ollama's native `/api`, or `model` is empty.
    pub fn new(
        endpoint_url: &str,
        model: &str,
        api_key: Option<SecretKey>,
    ) -> Result<Self, ProviderError> {
        let endpoint_url = validate_endpoint_url(endpoint_url)?;
        let model = validate_model_name(model)?;
        let kind = validation_kind(&api_key);
        let base = validate_base_url(kind, endpoint_url, api_key.is_some())?;
        let (_, meta) =
            build_provider_clients(base.bypass_proxy(), None, base.dns_policy(kind), None)?;
        let endpoint = embeddings_endpoint(&base.url)?;
        Ok(Self {
            meta,
            endpoint,
            model,
            api_key,
        })
    }

    /// Creates a new embedding client reusing hardened HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `endpoint_url` is malformed,
    /// points to a blocked/unsafe host or Ollama's native `/api`, or `model` is empty.
    pub fn new_with_pool(
        endpoint_url: &str,
        model: &str,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        let endpoint_url = validate_endpoint_url(endpoint_url)?;
        let model = validate_model_name(model)?;
        let kind = validation_kind(&api_key);
        let base = validate_base_url(kind, endpoint_url, api_key.is_some())?;
        let (_, meta) = pool.get_or_build(base.bypass_proxy(), base.dns_policy(kind))?;
        let mut endpoint = embeddings_endpoint(&base.url)?;
        pool.share_url_form(&mut endpoint);
        Ok(Self {
            meta,
            endpoint,
            model,
            api_key,
        })
    }

    /// Returns the configured embedding model identifier.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model
    }

    /// Returns the `/embeddings` URL that requests go to. This is the resolved
    /// URL until a server turns out to answer only the one the user typed.
    #[must_use]
    pub fn endpoint_url(&self) -> &str {
        self.endpoint.current()
    }

    /// Requests dense `f32` semantic embeddings for `inputs`, returning one
    /// vector per input in the same order.
    ///
    /// # Errors
    /// Returns [`ProviderError`] on transport, HTTP status, timeout, or
    /// malformed/inconsistent embedding payload errors.
    pub async fn embed(&self, inputs: &[&str]) -> Result<Vec<Vec<f32>>, ProviderError> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }

        let headers = self.auth_headers()?;
        let ctx = ReqCtx {
            label: "Embeddings",
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };

        let mut all_vectors = Vec::with_capacity(inputs.len());
        let mut expected_dim: Option<usize> = None;

        for chunk in inputs.chunks(MAX_EMBEDDING_BATCH_SIZE) {
            let payload = EmbeddingRequest {
                model: &self.model,
                input: chunk,
            };
            let value = self
                .endpoint
                .get_json(
                    |url| self.meta.post(url).headers(headers.clone()).json(&payload),
                    &ctx,
                )
                .await?;

            let parsed: EmbeddingResponse = serde_json::from_value(value).map_err(|e| {
                let hint = if self.endpoint_url().ends_with("/api/embeddings") {
                    "; if this is an Ollama server, use its `/v1` URL instead of `/api`"
                } else {
                    ""
                };
                ProviderError::Protocol(format!(
                    "Embeddings: invalid embedding response ({e}){hint}"
                ))
            })?;

            let ordered = validate_and_order_batch(parsed.data, chunk.len(), &mut expected_dim)?;
            all_vectors.extend(ordered);
        }

        Ok(all_vectors)
    }

    fn auth_headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut map = HeaderMap::new();
        if let Some(ref key) = self.api_key {
            insert_openai_auth_header(&mut map, self.endpoint.current(), key, "Embeddings")?;
        }
        Ok(map)
    }
}

fn validate_endpoint_url(raw: &str) -> Result<&str, ProviderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::InvalidConfig(
            "Embeddings: endpoint URL is required".into(),
        ));
    }
    Ok(trimmed)
}

fn validate_model_name(raw: &str) -> Result<String, ProviderError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::InvalidConfig(
            "Embeddings: model name is required".into(),
        ));
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProviderError::InvalidConfig(
            "Embeddings: model name must not contain control characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Uses `ProviderKind::Ollama` when no API key is attached (allowing local LAN
/// `http://` Ollama/LM Studio instances), and `ProviderKind::OpenAiCompatible`
/// when an API key is present (requiring `https://` for any non-loopback host).
fn validation_kind(api_key: &Option<SecretKey>) -> ProviderKind {
    if api_key.is_some() {
        ProviderKind::OpenAiCompatible
    } else {
        ProviderKind::Ollama
    }
}

/// Default ports of Ollama and LM Studio, which serve their OpenAI-compatible
/// API only under `/v1`.
const LOCAL_RUNTIME_PORTS: [u16; 2] = [11434, 1234];

/// Pairs the resolved URL for `base` with the plain `{base}/embeddings`, which
/// servers such as Infinity use at their root.
fn embeddings_endpoint(base: &str) -> Result<FallbackUrl, ProviderError> {
    let path = base
        .split_once('?')
        .map_or(base, |(p, _)| p)
        .trim_end_matches('/');
    let as_typed = if path.ends_with("/embeddings") {
        base.to_owned()
    } else {
        join_url(base, "embeddings")
    };
    let as_typed = with_azure_api_version(as_typed);
    Ok(FallbackUrl::new(resolve_embeddings_url(base)?, &as_typed))
}

/// Resolves the `/embeddings` URL that requests for the configured `base` go to
/// first. If it answers 404, [`OpenAiEmbeddingClient`] tries `{base}/embeddings`.
///
/// - A bare server root (`https://host`) becomes `/v1/embeddings`.
/// - On a local or LAN Ollama / LM Studio port, a missing `/v1` is added.
/// - Any other base gets `/embeddings` appended, and a full `/embeddings` URL
///   is kept as is.
/// - Azure OpenAI deployment URLs (`/openai/deployments/<dep>`) gain the
///   default `api-version` query parameter when omitted.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if `base` is not a URL, or if it
/// points to the native `/api` of Ollama or LM Studio on its default port, whose
/// schema is not OpenAI-compatible.
pub fn resolve_embeddings_url(base: &str) -> Result<String, ProviderError> {
    let base = match base.trim().split_once('?') {
        Some((path, query)) => format!("{}?{query}", path.trim_end_matches('/')),
        None => base.trim().trim_end_matches('/').to_owned(),
    };
    let url = Url::parse(&base)
        .map_err(|e| ProviderError::InvalidConfig(format!("Embeddings: invalid base URL ({e})")))?;
    let segments: Vec<&str> = url
        .path_segments()
        .map(|parts| parts.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let is_local_runtime = classify_host(&url) != HostClass::Public
        && url.port().is_some_and(|p| LOCAL_RUNTIME_PORTS.contains(&p));

    // `/api` is only known to be a native API on a local runtime port. Elsewhere
    // it can be OpenAI-compatible, as in Open WebUI.
    if is_local_runtime
        && matches!(
            segments.as_slice(),
            ["api"] | ["api", "embed" | "embeddings"]
        )
    {
        return Err(ProviderError::InvalidConfig(
            "Embeddings: the native `/api` endpoint is not OpenAI-compatible; \
             use the server's `/v1` URL instead (for example http://127.0.0.1:11434/v1)"
                .into(),
        ));
    }

    let resolved = match segments.as_slice() {
        [] => join_url(&base, "v1/embeddings"),
        ["embeddings"] if is_local_runtime => {
            join_url(base.trim_end_matches("/embeddings"), "v1/embeddings")
        }
        [.., "embeddings"] => base,
        _ if is_local_runtime => join_url(&with_api_version(&base, "v1"), "embeddings"),
        _ => join_url(&base, "embeddings"),
    };
    Ok(with_azure_api_version(resolved))
}

fn validate_and_order_batch(
    mut data: Vec<EmbeddingDatum>,
    expected_len: usize,
    expected_dim: &mut Option<usize>,
) -> Result<Vec<Vec<f32>>, ProviderError> {
    if data.len() != expected_len {
        return Err(ProviderError::Protocol(format!(
            "Embeddings: expected {expected_len} vectors, received {}",
            data.len()
        )));
    }
    data.sort_by_key(|d| d.index);

    let mut out = Vec::with_capacity(expected_len);
    for (slot, datum) in data.into_iter().enumerate() {
        if datum.index != slot {
            return Err(ProviderError::Protocol(format!(
                "Embeddings: missing or duplicate embedding index {slot}"
            )));
        }
        if datum.embedding.is_empty() {
            return Err(ProviderError::Protocol(
                "Embeddings: received empty embedding vector".into(),
            ));
        }
        if datum.embedding.iter().any(|v| !v.is_finite()) {
            return Err(ProviderError::Protocol(
                "Embeddings: received non-finite value in embedding vector".into(),
            ));
        }
        match *expected_dim {
            Some(dim) if dim != datum.embedding.len() => {
                return Err(ProviderError::Protocol(format!(
                    "Embeddings: inconsistent embedding dimensionality (expected {dim}, got {})",
                    datum.embedding.len()
                )));
            }
            None => *expected_dim = Some(datum.embedding.len()),
            _ => {}
        }
        out.push(datum.embedding);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versionless_embedding_bases_resolve_to_v1() {
        for (base, expected) in [
            (
                "http://127.0.0.1:11434",
                "http://127.0.0.1:11434/v1/embeddings",
            ),
            (
                "http://127.0.0.1:11434/",
                "http://127.0.0.1:11434/v1/embeddings",
            ),
            (
                "http://127.0.0.1:1234",
                "http://127.0.0.1:1234/v1/embeddings",
            ),
            (
                "http://localhost:11434/embeddings",
                "http://localhost:11434/v1/embeddings",
            ),
            (
                "http://192.168.1.5:11434/ollama",
                "http://192.168.1.5:11434/ollama/v1/embeddings",
            ),
            (
                "https://api.openai.com",
                "https://api.openai.com/v1/embeddings",
            ),
            // Versioned, prefixed and full URLs keep the path the user gave.
            (
                "http://127.0.0.1:11434/v1",
                "http://127.0.0.1:11434/v1/embeddings",
            ),
            (
                "http://127.0.0.1:1234/api/v0",
                "http://127.0.0.1:1234/api/v0/embeddings",
            ),
            (
                "http://127.0.0.1:11434/v1/embeddings",
                "http://127.0.0.1:11434/v1/embeddings",
            ),
            (
                "https://gw.example.com/openai",
                "https://gw.example.com/openai/embeddings",
            ),
            (
                "https://gw.example.com/embeddings",
                "https://gw.example.com/embeddings",
            ),
            // Open WebUI serves an OpenAI-compatible API under `/api`.
            (
                "http://127.0.0.1:3000/api",
                "http://127.0.0.1:3000/api/embeddings",
            ),
            (
                "https://gw.example.com/api/embeddings",
                "https://gw.example.com/api/embeddings",
            ),
        ] {
            assert_eq!(
                resolve_embeddings_url(base).expect(base),
                expected,
                "base {base}"
            );
        }
    }

    #[test]
    fn native_ollama_api_base_is_rejected_with_a_v1_hint() {
        for base in [
            "http://127.0.0.1:11434/api",
            "http://127.0.0.1:11434/api/",
            "http://127.0.0.1:11434/api/embed",
            "http://127.0.0.1:11434/api/embeddings",
            "http://192.168.1.5:11434/api",
            "http://127.0.0.1:1234/api",
        ] {
            let err = OpenAiEmbeddingClient::new(base, "m", None).expect_err(base);
            assert!(matches!(err, ProviderError::InvalidConfig(_)), "{base}");
            assert!(err.to_string().contains("/v1"), "{base}: {err}");
        }
    }

    #[test]
    fn azure_openai_embeddings_urls_and_auth_headers() {
        let default_url =
            resolve_embeddings_url("https://contoso.openai.azure.com/openai/deployments/embed")
                .expect("azure embed");
        assert_eq!(
            default_url,
            format!(
                "https://contoso.openai.azure.com/openai/deployments/embed/embeddings?api-version={}",
                crate::http::DEFAULT_AZURE_OPENAI_API_VERSION
            )
        );
        let custom_url = resolve_embeddings_url(
            "https://contoso.openai.azure.com/openai/deployments/embed/?api-version=2025-01-01-preview",
        )
        .expect("custom azure embed");
        assert_eq!(
            custom_url,
            "https://contoso.openai.azure.com/openai/deployments/embed/embeddings?api-version=2025-01-01-preview"
        );
        let full_url = resolve_embeddings_url(
            "https://contoso.openai.azure.com/openai/deployments/embed/embeddings?api-version=2025-01-01-preview",
        )
        .expect("full azure embed");
        assert_eq!(
            full_url,
            "https://contoso.openai.azure.com/openai/deployments/embed/embeddings?api-version=2025-01-01-preview"
        );
        let v1_url =
            resolve_embeddings_url("https://contoso.openai.azure.com/openai/v1").expect("azure v1");
        assert_eq!(
            v1_url,
            "https://contoso.openai.azure.com/openai/v1/embeddings"
        );

        let client = OpenAiEmbeddingClient::new(
            "https://contoso.openai.azure.com/openai/deployments/embed",
            "text-embedding-3-large",
            Some(SecretKey::new("azure-embed-key-963")),
        )
        .expect("azure embedding client");
        assert_eq!(client.endpoint_url(), default_url);
        let headers = client.auth_headers().expect("headers");
        let api_key = headers.get("api-key").expect("api-key");
        assert!(api_key.is_sensitive());
        assert_eq!(api_key.to_str().expect("str"), "azure-embed-key-963");
        assert!(headers.get("authorization").is_none());
    }
}
