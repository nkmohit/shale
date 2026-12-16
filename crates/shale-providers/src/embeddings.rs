//! OpenAI-compatible & Ollama `/v1/embeddings` HTTP client for optional
//! semantic knowledge base embeddings.
//!
//! Works with local Ollama (`http://127.0.0.1:11434/v1`), LM Studio
//! (`http://127.0.0.1:1234/v1`), vLLM, OpenAI (`https://api.openai.com/v1`),
//! and any OpenAI-compatible `/v1/embeddings` endpoint. Uses the same hardened
//! URL validation, connect-time DNS pinning, redirect blocking, and bounded
//! JSON body reading as chat providers.

use reqwest::header::{AUTHORIZATION, HeaderMap};
use serde::{Deserialize, Serialize};
use shale_core::provider::{ProviderKind, SecretKey};

use crate::error::ProviderError;
use crate::http::{
    HardenedClient, HttpClientPool, ReqCtx, build_provider_clients, get_json, join_url,
    sensitive_header, validate_base_url,
};

/// Maximum number of texts accepted in a single `/v1/embeddings` request.
pub const MAX_EMBEDDING_BATCH_SIZE: usize = 64;

/// Hardened HTTP client for OpenAI-compatible and Ollama `/v1/embeddings`
/// endpoints.
#[derive(Debug, Clone)]
pub struct OpenAiEmbeddingClient {
    meta: HardenedClient,
    endpoint_url: String,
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
    /// points to a blocked/unsafe host, or `model` is empty.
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
        let full_endpoint = resolve_embeddings_url(&base.url);
        Ok(Self {
            meta,
            endpoint_url: full_endpoint,
            model,
            api_key,
        })
    }

    /// Creates a new embedding client reusing hardened HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if `endpoint_url` is malformed,
    /// points to a blocked/unsafe host, or `model` is empty.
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
        let full_endpoint = resolve_embeddings_url(&base.url);
        Ok(Self {
            meta,
            endpoint_url: full_endpoint,
            model,
            api_key,
        })
    }

    /// Returns the configured embedding model identifier.
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model
    }

    /// Returns the resolved `/embeddings` endpoint URL.
    #[must_use]
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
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
        };

        let mut all_vectors = Vec::with_capacity(inputs.len());
        let mut expected_dim: Option<usize> = None;

        for chunk in inputs.chunks(MAX_EMBEDDING_BATCH_SIZE) {
            let payload = EmbeddingRequest {
                model: &self.model,
                input: chunk,
            };
            let value = get_json(
                || {
                    self.meta
                        .post(&self.endpoint_url)
                        .headers(headers.clone())
                        .json(&payload)
                },
                &ctx,
            )
            .await?;

            let parsed: EmbeddingResponse = serde_json::from_value(value).map_err(|e| {
                ProviderError::Protocol(format!("Embeddings: invalid embedding response ({e})"))
            })?;

            let ordered = validate_and_order_batch(parsed.data, chunk.len(), &mut expected_dim)?;
            all_vectors.extend(ordered);
        }

        Ok(all_vectors)
    }

    fn auth_headers(&self) -> Result<HeaderMap, ProviderError> {
        let mut map = HeaderMap::new();
        if let Some(ref key) = self.api_key {
            let val = sensitive_header("Bearer ", key, "Embeddings")?;
            map.insert(AUTHORIZATION, val);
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

fn resolve_embeddings_url(normalized_base: &str) -> String {
    if normalized_base.ends_with("/embeddings") {
        normalized_base.to_owned()
    } else {
        join_url(normalized_base, "/embeddings")
    }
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
