//! Curated OpenAI-compatible provider presets and concurrent loopback local
//! runtime discovery.
//!
//! Each [`ProviderPreset`] bundles a verified endpoint, an OS keychain account
//! identifier (never plaintext credentials), an environment-variable hint with
//! a read-only [`SecretKey`] lookup helper, documentation link, and curated
//! default [`ModelInfo`] entries with accurate context windows, capabilities,
//! and per-million-token pricing.
//!
//! Local inference runtimes (`Ollama`, `LM Studio`, `llama.cpp server`, `vLLM`,
//! `Jan`, `LocalAI`, `MLX LM Server`, `KoboldCpp`) can be probed concurrently
//! on strict loopback addresses via [`discover_local_runtimes`].

mod catalog;
mod cloud;
mod discovery;
mod local;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use shale_core::ids::ProviderId;
use shale_core::provider::{ModelInfo, ProviderConfig, ProviderKind, SecretKey};

use crate::error::ProviderError;
use crate::http::{HostClass, validate_base_url};

pub use catalog::{
    builtin_provider_presets, find_provider_preset, find_provider_preset_by_url,
    presets_by_category,
};
pub use discovery::{
    DiscoveredLocalRuntime, LocalProbeKind, LocalRuntimeTarget, default_local_runtime_targets,
    discover_local_runtimes, discover_local_runtimes_at, validate_loopback_probe_url,
};

/// Upper bound on any local discovery probe timeout so callers cannot hang.
pub const MAX_LOCAL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum response body size read from a local runtime probe (2 MiB).
pub const MAX_LOCAL_DISCOVERY_BODY_BYTES: usize = 2 * 1024 * 1024;

fn default_requires_api_key() -> bool {
    true
}

/// Deployment category for a [`ProviderPreset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetCategory {
    /// Hosted cloud and fast-inference APIs.
    #[default]
    Cloud,
    /// Multi-provider routing proxies and enterprise AI gateways.
    Gateway,
    /// Local loopback inference runtimes running on the user's machine.
    Local,
}

/// A curated provider preset that converts cleanly into a [`ProviderConfig`]
/// backed by Shale's OpenAI-compatible or local provider transports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPreset {
    /// Stable lowercase slug identifying this preset (e.g. `"groq"`, `"deepseek"`).
    pub id: String,
    /// Human-readable provider name shown in settings and model pickers.
    pub display_name: String,
    /// Concise summary of the provider and its strengths.
    pub description: String,
    /// Underlying transport kind (`OpenAiCompatible`, `Ollama`, or `LmStudio`).
    pub kind: ProviderKind,
    /// Pre-filled API base URL (no trailing slash; `https://` for remote, loopback `http://` for local).
    pub base_url: String,
    /// OS keychain account identifier used to store the API key securely.
    pub keychain_account: String,
    /// Standard environment variable name documented by the provider (empty if none).
    pub api_key_env_hint: String,
    /// Official provider API documentation URL (`https://`).
    pub docs_url: String,
    /// Curated default models with capability flags and USD pricing metadata.
    pub default_models: Vec<ModelInfo>,
    /// Deployment category (`cloud`, `gateway`, or `local`).
    #[serde(default)]
    pub category: PresetCategory,
    /// Whether this preset typically requires an API key for requests.
    #[serde(default = "default_requires_api_key")]
    pub requires_api_key: bool,
    /// Whether `base_url` contains placeholder segments (such as Azure resource
    /// name or Cloudflare account/gateway ID) that users should customize.
    #[serde(default)]
    pub url_is_template: bool,
}

impl ProviderPreset {
    /// Converts this preset into a [`ProviderConfig`] ready for [`crate::build_provider`].
    ///
    /// Raw API keys are intentionally excluded; credentials are stored in the OS
    /// keychain under [`Self::keychain_account`].
    #[must_use]
    pub fn to_provider_config(&self) -> ProviderConfig {
        ProviderConfig {
            id: ProviderId::new(),
            kind: self.kind,
            display_name: self.display_name.clone(),
            base_url: self.base_url.clone(),
            enabled: true,
            keychain_account: self.keychain_account.clone(),
        }
    }

    /// Returns `true` if this preset targets a local inference runtime.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self.category, PresetCategory::Local) || self.kind.is_local()
    }

    /// Looks up a curated model in [`Self::default_models`] by ID (case-insensitive).
    #[must_use]
    pub fn find_model(&self, model_id: &str) -> Option<&ModelInfo> {
        let needle = model_id.trim();
        self.default_models
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(needle))
    }

    /// Reads the API key from the process environment variable named by
    /// [`Self::api_key_env_hint`], wrapping any non-empty value in a [`SecretKey`].
    ///
    /// Strictly read-only and never logs the variable's value.
    #[must_use]
    pub fn read_env_api_key(&self) -> Option<SecretKey> {
        read_api_key_from_env(&self.api_key_env_hint)
    }

    /// Pure variant of [`Self::read_env_api_key`] backed by a caller-supplied
    /// lookup function, suitable for deterministic testing without process env mutation.
    #[must_use]
    pub fn read_env_api_key_with<F>(&self, lookup: F) -> Option<SecretKey>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        read_api_key_with(&self.api_key_env_hint, lookup)
    }

    /// Validates that this preset's `base_url` and `docs_url` satisfy transport
    /// security and SSRF constraints.
    ///
    /// Hosted presets strictly require `https://`. Local presets (and loopback
    /// proxies such as LiteLLM on `127.0.0.1`) allow `http://` only on strict
    /// loopback addresses. Documentation URLs always require `https://`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if either URL is malformed,
    /// uses an unsafe scheme, or targets a blocked address.
    pub fn validate(&self) -> Result<(), ProviderError> {
        let validated = validate_base_url(self.kind, &self.base_url, self.requires_api_key)?;
        let allow_loopback_http =
            self.category == PresetCategory::Local || self.id.eq_ignore_ascii_case("litellm");
        if !validated.url.starts_with("https://")
            && !(allow_loopback_http && validated.host_class == HostClass::Loopback)
        {
            return Err(ProviderError::InvalidConfig(format!(
                "{}: preset base URL must use https://",
                self.display_name
            )));
        }
        let docs = validate_base_url(ProviderKind::OpenAiCompatible, &self.docs_url, false)?;
        if !docs.url.starts_with("https://") {
            return Err(ProviderError::InvalidConfig(format!(
                "{}: preset docs URL must use https://",
                self.display_name
            )));
        }
        Ok(())
    }
}

/// Validates that `env_var` is a safe POSIX-style identifier (`[A-Za-z_][A-Za-z0-9_]*`).
fn is_valid_env_var_name(env_var: &str) -> bool {
    let mut bytes = env_var.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Read-only helper that looks up an API key from the process environment without
/// ever logging or echoing the secret value.
#[must_use]
pub fn read_api_key_from_env(env_var: &str) -> Option<SecretKey> {
    read_api_key_with(env_var, |name| std::env::var(name).ok())
}

/// Pure read-only API key lookup helper accepting a custom environment lookup closure.
#[must_use]
pub fn read_api_key_with<F>(env_var: &str, lookup: F) -> Option<SecretKey>
where
    F: FnOnce(&str) -> Option<String>,
{
    let name = env_var.trim();
    if !is_valid_env_var_name(name) {
        return None;
    }
    let raw = lookup(name)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(SecretKey::new(trimmed))
}

/// Renders a validated Azure OpenAI base URL from a resource name (and optional
/// deployment path segment).
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if `resource_name` contains invalid
/// hostname characters or if the resulting URL fails security validation.
pub fn azure_openai_base_url(
    resource_name: &str,
    deployment: Option<&str>,
) -> Result<String, ProviderError> {
    let resource = resource_name.trim();
    if resource.is_empty()
        || resource.starts_with('-')
        || resource.ends_with('-')
        || !resource
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(ProviderError::InvalidConfig(
            "Azure OpenAI resource name must contain only ASCII letters, digits, and hyphens"
                .to_owned(),
        ));
    }
    let url = match deployment.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dep) => {
            if !dep
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(ProviderError::InvalidConfig(
                    "Azure OpenAI deployment name contains invalid path characters".to_owned(),
                ));
            }
            format!("https://{resource}.openai.azure.com/openai/deployments/{dep}")
        }
        None => format!("https://{resource}.openai.azure.com/openai/v1"),
    };
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, &url, true)?;
    Ok(validated.url)
}

/// Renders a validated Cloudflare AI Gateway OpenAI-compatible base URL.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if `account_id` or `gateway_id`
/// contains invalid path characters.
pub fn cloudflare_ai_gateway_base_url(
    account_id: &str,
    gateway_id: &str,
) -> Result<String, ProviderError> {
    let account = account_id.trim();
    let gateway = gateway_id.trim();
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if !valid_seg(account) || !valid_seg(gateway) {
        return Err(ProviderError::InvalidConfig(
            "Cloudflare AI Gateway account_id and gateway_id must be non-empty alphanumeric/hyphen/underscore slugs"
                .to_owned(),
        ));
    }
    let url = format!("https://gateway.ai.cloudflare.com/v1/{account}/{gateway}/compat");
    let validated = validate_base_url(ProviderKind::OpenAiCompatible, &url, true)?;
    Ok(validated.url)
}
