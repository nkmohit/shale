//! LLM provider definitions, secret handling, model metadata, usage, pricing, and latency.

use std::fmt;
use std::ops::{Add, AddAssign};
use std::sync::atomic::{Ordering, compiler_fence};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::CoreResult;
use crate::ids::ProviderId;
use crate::throughput::GenerationSample;

/// Supported model provider backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAi,
    Anthropic,
    Google,
    OpenRouter,
    OpenAiCompatible,
    Ollama,
    LmStudio,
}

impl ProviderKind {
    /// All built-in provider kinds in display order.
    pub const ALL: &'static [Self] = &[
        Self::OpenAi,
        Self::Anthropic,
        Self::Google,
        Self::OpenRouter,
        Self::OpenAiCompatible,
        Self::Ollama,
        Self::LmStudio,
    ];

    /// Human-readable provider display name.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::Google => "Google Gemini",
            Self::OpenRouter => "OpenRouter",
            Self::OpenAiCompatible => "OpenAI-Compatible",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
        }
    }

    /// Default API base URL for this provider.
    #[must_use]
    pub const fn default_base_url(&self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com/v1",
            Self::Google => "https://generativelanguage.googleapis.com/v1beta",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::OpenAiCompatible => "",
            Self::Ollama => "http://localhost:11434",
            Self::LmStudio => "http://localhost:1234/v1",
        }
    }

    /// Whether this provider runs locally without cloud API billing.
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Ollama | Self::LmStudio)
    }

    /// Whether an API key is typically required for requests.
    #[must_use]
    pub const fn requires_api_key(&self) -> bool {
        !self.is_local()
    }

    /// Standard environment variable name checked as a fallback for this provider.
    #[must_use]
    pub const fn env_var_name(&self) -> Option<&'static str> {
        match self {
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::Google => Some("GEMINI_API_KEY"),
            Self::OpenRouter => Some("OPENROUTER_API_KEY"),
            Self::OpenAiCompatible | Self::Ollama | Self::LmStudio => None,
        }
    }

    /// Default OS keychain account slug for this provider.
    #[must_use]
    pub const fn default_keychain_account(&self) -> &'static str {
        match self {
            Self::OpenAi => "provider:openai",
            Self::Anthropic => "provider:anthropic",
            Self::Google => "provider:google",
            Self::OpenRouter => "provider:openrouter",
            Self::OpenAiCompatible => "provider:openai_compatible",
            Self::Ollama => "provider:ollama",
            Self::LmStudio => "provider:lm_studio",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Persisted configuration for an LLM provider.
///
/// Raw API keys are intentionally excluded from this struct; credentials are
/// referenced exclusively by [`keychain_account`](Self::keychain_account) and
/// stored via a [`SecretStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: ProviderId,
    pub kind: ProviderKind,
    pub display_name: String,
    pub base_url: String,
    pub enabled: bool,
    pub keychain_account: String,
}

impl ProviderConfig {
    /// Creates a new configuration with defaults for the given [`ProviderKind`].
    #[must_use]
    pub fn for_kind(kind: ProviderKind) -> Self {
        Self {
            id: ProviderId::new(),
            kind,
            display_name: kind.display_name().to_owned(),
            base_url: kind.default_base_url().to_owned(),
            enabled: matches!(
                kind,
                ProviderKind::OpenAi
                    | ProviderKind::Anthropic
                    | ProviderKind::Google
                    | ProviderKind::Ollama
            ),
            keychain_account: kind.default_keychain_account().to_owned(),
        }
    }

    /// Returns a deterministic default set of provider configurations.
    #[must_use]
    pub fn default_configs() -> Vec<Self> {
        ProviderKind::ALL
            .iter()
            .enumerate()
            .map(|(idx, &kind)| {
                let mut cfg = Self::for_kind(kind);
                cfg.id = ProviderId::from_uuid(Uuid::from_u128(
                    0x54a1_e000_0000_7000_8000_0000_0001_0000 + idx as u128,
                ));
                cfg
            })
            .collect()
    }
}

/// Sensitive API key wrapper that redacts itself in [`Debug`] and [`Display`],
/// refuses serialization, and zeroes its memory on [`Drop`].
#[derive(Clone, PartialEq, Eq)]
pub struct SecretKey(String);

impl SecretKey {
    /// Wraps a raw secret string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the underlying secret value at the point of authenticated use.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Returns `true` if the secret is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the byte length of the secret.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Drop for SecretKey {
    fn drop(&mut self) {
        // Move the backing buffer out so we can overwrite every allocated byte
        // (including spare capacity beyond `len`) with volatile writes before
        // releasing memory.
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        let cap = bytes.capacity();
        let ptr = bytes.as_mut_ptr();
        for offset in 0..cap {
            // SAFETY: `ptr` is uniquely owned by `bytes` and valid for writes
            // across `0..cap` bytes. `write_volatile` prevents dead-store elimination.
            unsafe {
                std::ptr::write_volatile(ptr.add(offset), 0u8);
            }
        }
        compiler_fence(Ordering::SeqCst);
        bytes.clear();
    }
}

/// What happens to changes made while the OS keychain is unavailable.
///
/// Shale checks the keychain once, at startup. If that check answers late, the
/// changes are applied and replace what the keychain holds. If it has failed,
/// nothing is applied before a restart. Every text that calls a secret "session
/// only" must add this, and it has to be true in both cases.
///
/// A macro, so that it can be used in `concat!`.
#[macro_export]
macro_rules! late_keychain_note {
    () => {
        "Shale checks the OS keychain only when it starts. If that check is still waiting and succeeds before a restart, Shale applies your changes there, and they replace what is stored."
    };
}

/// Abstract secret storage backend implemented by OS keychain or in-memory test stores.
pub trait SecretStore: Send + Sync {
    /// Retrieves the secret stored under `account`, if present.
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>>;

    /// Stores or overwrites the secret under `account`.
    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()>;

    /// Deletes the secret stored under `account`. Succeeds if already absent.
    fn delete(&self, account: &str) -> CoreResult<()>;

    /// Returns `true` if a non-empty secret exists for `account`.
    fn has(&self, account: &str) -> CoreResult<bool> {
        Ok(self.get(account)?.is_some_and(|k| !k.is_empty()))
    }

    /// Returns `true` if stored secrets survive an application restart.
    ///
    /// Callers must check this before removing the only other copy of a
    /// credential. The default is the safe answer for volatile stores.
    fn is_persistent(&self) -> bool {
        false
    }

    /// Writes a change of `account` that so far exists only in this session to
    /// persistent storage, and fails if that is rejected. Does nothing if there is
    /// no such change or persistent storage is not in use.
    ///
    /// Saving a form that keeps an existing secret calls this, so that a value
    /// the user never typed again is not reported as saved while it is still only
    /// in memory. The one exception is a user who declines to create a place to
    /// save it: that succeeds, and [`Self::is_session_only`] stays `true`.
    fn persist_session_change(&self, _account: &str) -> CoreResult<()> {
        Ok(())
    }

    /// Whether the store holds a secret for `account` in memory only, so that it
    /// is lost on restart. `false` if it holds none, or holds it persistently.
    ///
    /// Check this after a successful write, so that the secret is not reported as
    /// saved for good.
    fn is_session_only(&self, _account: &str) -> bool {
        false
    }

    /// Returns `true` if persistent storage is known to accept a secret for a new
    /// account without asking the user first.
    ///
    /// This is checked only after a later save or removal of a secret. If it is
    /// `true` then, secrets that the user declined to create a place for are written
    /// too, so a store that can report such a refusal must implement it.
    fn stores_new_secrets_without_prompt(&self) -> bool {
        false
    }

    /// Whether a saved secret for `account` may exist although [`Self::get`] finds none, because
    /// persistent storage has not answered or cannot be reached.
    fn may_miss_saved_secret(&self, _account: &str) -> bool {
        false
    }

    /// Starts a group of changes that may need to be undone, for stores that
    /// cannot currently see every persisted secret.
    ///
    /// Normally `get` returns the true prior value, so callers can undo a change
    /// by writing that value back, and this returns `None`. While persistent
    /// storage is out of reach, an existing secret looks absent, and "restoring"
    /// that absence would delete it. Such a store returns a transaction that
    /// knows how to undo its own changes.
    fn begin_transaction(&self) -> Option<Box<dyn SecretTransaction + '_>> {
        None
    }
}

/// Undoable group of changes returned by [`SecretStore::begin_transaction`].
///
/// Changes apply immediately. Dropping the transaction keeps them. Other methods
/// of the store must not be called on the same thread while it is alive.
pub trait SecretTransaction {
    /// Stores or overwrites the secret under `account`.
    fn set(&mut self, account: &str, secret: &SecretKey) -> CoreResult<()>;

    /// Deletes the secret stored under `account`. Succeeds if already absent.
    fn delete(&mut self, account: &str) -> CoreResult<()>;

    /// Undoes every change made through this transaction.
    fn rollback(self: Box<Self>);
}

/// Reasoning effort level for reasoning-capable models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Low => f.write_str("low"),
            Self::Medium => f.write_str("medium"),
            Self::High => f.write_str("high"),
        }
    }
}

/// Token consumption metrics for a model invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    /// All generated tokens, including `reasoning_tokens`. Provider clients add reasoning
    /// that a provider reports separately, so cost, totals, and throughput never do.
    pub output_tokens: u64,
    /// The part of `output_tokens` spent on reasoning, or 0 when it was not reported.
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub cache_creation_tokens: u64,
}

impl TokenUsage {
    /// Total billed tokens (`input_tokens + output_tokens`).
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Output tokens without reasoning.
    #[must_use]
    pub const fn visible_output_tokens(&self) -> u64 {
        self.output_tokens.saturating_sub(self.reasoning_tokens)
    }
}

impl Add for TokenUsage {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self {
            input_tokens: self.input_tokens.saturating_add(rhs.input_tokens),
            output_tokens: self.output_tokens.saturating_add(rhs.output_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(rhs.reasoning_tokens),
            cached_tokens: self.cached_tokens.saturating_add(rhs.cached_tokens),
            cache_creation_tokens: self
                .cache_creation_tokens
                .saturating_add(rhs.cache_creation_tokens),
        }
    }
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

/// Per-million-token rates that replace a model's base rates for the whole request,
/// output included, once its prompt is longer than a threshold.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LongContextPricing {
    /// The tier applies to prompts with strictly more input tokens than this,
    /// counting cache reads and writes.
    pub above_prompt_tokens: u64,
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_per_million_usd: Option<f64>,
}

/// Per-million-token pricing for a model in USD.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_per_million_usd: Option<f64>,
    /// Higher rates for long prompts, for models priced by prompt length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPricing>,
}

impl ModelPricing {
    /// Constructs standard input/output pricing without distinct cache rates.
    #[must_use]
    pub const fn new(input_per_million_usd: f64, output_per_million_usd: f64) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: None,
            cache_write_input_per_million_usd: None,
            long_context: None,
        }
    }

    /// Constructs pricing including a discounted cached-input token rate.
    #[must_use]
    pub const fn with_cached(
        input_per_million_usd: f64,
        output_per_million_usd: f64,
        cached_input_per_million_usd: f64,
    ) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: Some(cached_input_per_million_usd),
            cache_write_input_per_million_usd: None,
            long_context: None,
        }
    }

    /// Constructs pricing including both cached-read and cache-write input token rates.
    #[must_use]
    pub const fn with_cache_rates(
        input_per_million_usd: f64,
        output_per_million_usd: f64,
        cached_input_per_million_usd: f64,
        cache_write_input_per_million_usd: f64,
    ) -> Self {
        Self {
            input_per_million_usd,
            output_per_million_usd,
            cached_input_per_million_usd: Some(cached_input_per_million_usd),
            cache_write_input_per_million_usd: Some(cache_write_input_per_million_usd),
            long_context: None,
        }
    }

    /// Zero-cost pricing for local inference models.
    #[must_use]
    pub const fn free() -> Self {
        Self::new(0.0, 0.0)
    }

    /// Estimates the USD cost of one request with the given [`TokenUsage`].
    ///
    /// `input_tokens` represents total input tokens inclusive of cached reads
    /// (`cached_tokens`) and cache writes (`cache_creation_tokens`). When
    /// `cached_input_per_million_usd` is configured, `cached_tokens` (clamped
    /// to `input_tokens`) are billed at the cached-read rate. When
    /// `cache_write_input_per_million_usd` is configured, `cache_creation_tokens`
    /// (clamped to the remaining input tokens) are billed at the cache-write rate.
    /// Any remaining input tokens are billed at `input_per_million_usd`.
    /// `output_tokens` represent total billed output tokens (including reasoning
    /// tokens where billed as output).
    ///
    /// When `input_tokens` exceeds the [`Self::long_context`] threshold, that
    /// tier's rates apply to every token instead. The tier depends on a single
    /// request's prompt, so do not pass usage summed over several requests; use
    /// [`Self::estimate_turn_cost_usd`] for that.
    #[must_use]
    pub fn estimate_cost_usd(&self, usage: &TokenUsage) -> f64 {
        self.estimate_turn_cost_usd(usage, 1)
    }

    /// Estimates the USD cost of a turn whose `usage` is the sum over
    /// `request_count` requests, such as the rounds of a tool loop.
    ///
    /// Only the sum is known, so the [`Self::long_context`] tier is chosen from
    /// the average prompt. Comparing the sum itself would bill many short
    /// prompts at long-prompt rates.
    #[must_use]
    pub fn estimate_turn_cost_usd(&self, usage: &TokenUsage, request_count: u64) -> f64 {
        let rates = self.rates_for_prompt(usage.input_tokens.div_ceil(request_count.max(1)));
        let mut remaining = usage.input_tokens;
        let cached_cost = match rates.cached_input_per_million_usd {
            Some(cached_rate) if usage.cached_tokens > 0 => {
                let cached = usage.cached_tokens.min(remaining);
                remaining = remaining.saturating_sub(cached);
                cached as f64 * cached_rate
            }
            _ => 0.0,
        };
        let cache_write_cost = match rates.cache_write_input_per_million_usd {
            Some(write_rate) if usage.cache_creation_tokens > 0 => {
                let written = usage.cache_creation_tokens.min(remaining);
                remaining = remaining.saturating_sub(written);
                written as f64 * write_rate
            }
            _ => 0.0,
        };
        let uncached_cost = remaining as f64 * rates.input_per_million_usd;
        let input_cost = (uncached_cost + cached_cost + cache_write_cost) / 1_000_000.0;
        let output_cost = (usage.output_tokens as f64 * rates.output_per_million_usd) / 1_000_000.0;
        input_cost + output_cost
    }

    /// Returns the flat rates that bill a request with `prompt_tokens` of input.
    fn rates_for_prompt(&self, prompt_tokens: u64) -> Self {
        match self.long_context {
            Some(long) if prompt_tokens > long.above_prompt_tokens => Self {
                input_per_million_usd: long.input_per_million_usd,
                output_per_million_usd: long.output_per_million_usd,
                cached_input_per_million_usd: long.cached_input_per_million_usd,
                cache_write_input_per_million_usd: long.cache_write_input_per_million_usd,
                long_context: None,
            },
            _ => Self {
                long_context: None,
                ..*self
            },
        }
    }

    /// Adds a long-context tier whose rates are multiples of the base rates.
    fn with_long_context_multipliers(mut self, tier: LongContextMultipliers) -> Self {
        self.long_context = Some(LongContextPricing {
            above_prompt_tokens: tier.above_prompt_tokens,
            input_per_million_usd: self.input_per_million_usd * tier.input,
            output_per_million_usd: self.output_per_million_usd * tier.output,
            cached_input_per_million_usd: self
                .cached_input_per_million_usd
                .map(|rate| rate * tier.input),
            cache_write_input_per_million_usd: self
                .cache_write_input_per_million_usd
                .map(|rate| rate * tier.input),
        });
        self
    }
}

/// Latency and throughput measurements for a streamed model response.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResponseLatency {
    /// Time to first token in milliseconds.
    pub ttft_ms: u64,
    /// Total wall-clock response duration in milliseconds.
    pub total_ms: u64,
    /// Generation throughput in output tokens per second of streaming time, or `0.0` when it
    /// could not be measured. [`GenerationMeter`](crate::throughput::GenerationMeter)
    /// documents which tokens and which time are counted.
    pub tokens_per_sec: f64,
}

impl ResponseLatency {
    /// Computes [`ResponseLatency`] for output that streamed without pause from `ttft_ms` to
    /// `total_ms`.
    ///
    /// `output_tokens` must count only tokens generated in that span, so leave out hidden
    /// reasoning. Spans below [`MIN_GENERATION_WINDOW_MS`](crate::MIN_GENERATION_WINDOW_MS)
    /// give no throughput.
    #[must_use]
    pub fn from_metrics(ttft_ms: u64, total_ms: u64, output_tokens: u64) -> Self {
        Self::from_generation(
            ttft_ms,
            total_ms,
            Some(GenerationSample {
                tokens: output_tokens,
                streaming_ms: total_ms.saturating_sub(ttft_ms),
            }),
        )
    }

    /// Computes [`ResponseLatency`] with throughput taken from a measured `generation`.
    #[must_use]
    pub fn from_generation(
        ttft_ms: u64,
        total_ms: u64,
        generation: Option<GenerationSample>,
    ) -> Self {
        Self {
            ttft_ms,
            total_ms,
            tokens_per_sec: generation
                .and_then(|sample| sample.tokens_per_sec())
                .unwrap_or(0.0),
        }
    }

    /// Throughput in tokens per second, or `None` when it could not be measured.
    #[must_use]
    pub fn measured_tokens_per_sec(&self) -> Option<f64> {
        (self.tokens_per_sec.is_finite() && self.tokens_per_sec > 0.0)
            .then_some(self.tokens_per_sec)
    }

    /// Timing of a reply that is a picture. It has no speed: the picture and its token
    /// count arrive in one piece at the end, so a rate would only measure the download.
    #[must_use]
    pub fn without_speed(ttft_ms: u64, total_ms: u64) -> Self {
        Self::from_metrics(ttft_ms, total_ms, 0)
    }
}

/// Capabilities and metadata describing an available model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider_kind: ProviderKind,
    pub display_name: String,
    pub context_window: u32,
    pub max_output_tokens: u32,
    /// Whether the model accepts image input.
    ///
    /// `None` means the provider did not say and the model id is not recognized. Only
    /// `Some(false)` may be used to hold back images; an unknown model must never be blocked.
    pub supports_vision: Option<bool>,
    pub supports_tools: bool,
    pub supports_reasoning: bool,
    /// Whether prompts sent to this model produce images instead of (or next
    /// to) text. Absent in catalogs written before the capability existed.
    #[serde(default)]
    pub supports_image_output: bool,
    pub pricing: Option<ModelPricing>,
}

/// Sampling and generation parameters for a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelParams {
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub system_prompt: Option<String>,
    /// Whether MCP tools are offered to the model. Turning it off keeps every MCP server
    /// connected but leaves the tool schemas out of the request.
    #[serde(default = "default_tools_enabled")]
    pub tools_enabled: bool,
    /// The request may only go to this computer or the local network. Set by presets that promise
    /// this ("Local Private"). It travels with every request and is stored with the chat, so the
    /// engine refuses a hosted endpoint even after the preset was edited or deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub local_only: bool,
}

/// Presets and preferences saved before the toggle existed always sent tools.
const fn default_tools_enabled() -> bool {
    true
}

impl Default for ModelParams {
    fn default() -> Self {
        Self {
            temperature: Some(0.7),
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            system_prompt: None,
            tools_enabled: default_tools_enabled(),
            local_only: false,
        }
    }
}

/// Looks up built-in default pricing for major OpenAI, Anthropic, Google, DeepSeek,
/// and Mistral models. Strips provider prefixes such as `"openai/"` or `"anthropic/"`
/// (common on OpenRouter) before matching, and treats explicit local runtime prefixes
/// (`"ollama/"`, `"lmstudio/"`, `"lm-studio/"`, `"local/"`) as zero-cost.
///
/// OpenRouter's `:free` variants (e.g. `deepseek/deepseek-r1:free`) are zero-cost too.
/// Any other `:tag` resolves to its base model.
///
/// Bare open-weight model ids (e.g. `llama-3.3-70b-versatile`, `qwen-qwq-32b`) are
/// NOT assumed free here because cloud providers (Groq, Cerebras, OpenRouter, etc.)
/// bill for them; local providers (`Ollama`, `LmStudio`) are priced at `$0.00` by
/// [`estimate_cost_for_model`] via [`ProviderKind::is_local`].
///
/// Returns the rates in effect now. Use [`default_model_pricing_at`] for usage recorded
/// at another time.
#[must_use]
pub fn default_model_pricing(model_id: &str) -> Option<ModelPricing> {
    default_model_pricing_at(model_id, Utc::now())
}

fn has_local_runtime_prefix(lower: &str) -> bool {
    lower.starts_with("ollama/")
        || lower.starts_with("lmstudio/")
        || lower.starts_with("lm-studio/")
        || lower.starts_with("local/")
        || lower == "ollama"
        || lower == "lmstudio"
        || lower == "lm-studio"
}

/// Returns `true` for ids that cost nothing whatever their base model charges: explicit
/// local runtime prefixes and OpenRouter's `:free` variants.
///
/// Checked before any price row or scheduled change, because `matches_model_prefix`
/// accepts `:` as a delimiter and would bill a `:free` variant at its base model's rates.
fn is_zero_cost_id(lower: &str) -> bool {
    has_local_runtime_prefix(lower) || lower.ends_with(":free")
}

/// [`default_model_pricing`] with the rates that were in effect at `at`.
#[must_use]
pub fn default_model_pricing_at(model_id: &str, at: DateTime<Utc>) -> Option<ModelPricing> {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }

    if is_zero_cost_id(&lower) {
        return Some(ModelPricing::free());
    }
    if let Some(changed) = scheduled_model_pricing_at(&lower, at) {
        return Some(changed);
    }

    let normalized = lower.rsplit('/').next().unwrap_or(&lower);
    if is_unpriced_resale_id(&lower, normalized) {
        return None;
    }

    // Order more-specific prefixes before general prefixes.
    const TABLE: &[(&str, ModelPricing)] = &[
        // OpenAI image models: text input and image output token rates. The image
        // request sends text only, so the image-input rate never applies.
        ("gpt-image-1-mini", ModelPricing::new(2.00, 8.00)),
        ("gpt-image-1.5", ModelPricing::new(5.00, 32.00)),
        ("gpt-image-1", ModelPricing::new(5.00, 40.00)),
        ("gpt-image-2", ModelPricing::new(5.00, 30.00)),
        // Gemini image models: text rates only. Images are priced per image by
        // `default_image_price_usd`.
        ("gemini-nano-banana-3", ModelPricing::new(1.50, 7.50)),
        ("gemini-nano-banana-2.1", ModelPricing::new(1.50, 7.50)),
        ("gemini-3.1-flash-image", ModelPricing::new(0.50, 3.00)),
        // OpenAI standard short-context rates, checked 2026-12-23 against
        // https://developers.openai.com/api/docs/pricing. GPT-5.6 and later also bill
        // cache writes; the 30-minute write rate is used. Models without a cached rate
        // on that page (the `-pro` ids) bill cached input at the full input rate.
        (
            "gpt-6.3-astra",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.40, 10.00),
        ),
        (
            "gpt-6.2-astra",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.40, 10.00),
        ),
        (
            "gpt-6-astra",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "gpt-6.2-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "gpt-6.1-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "gpt-6-sol",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.20, 2.50),
        ),
        (
            "gpt-6.1-terra",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.05, 1.25),
        ),
        (
            "gpt-6-luna",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "gpt-5.6-sol",
            ModelPricing::with_cache_rates(5.00, 30.00, 0.50, 6.25),
        ),
        (
            "gpt-5.6-terra",
            ModelPricing::with_cache_rates(2.00, 12.00, 0.20, 2.50),
        ),
        (
            "gpt-5.6-luna",
            ModelPricing::with_cache_rates(0.20, 1.20, 0.02, 0.25),
        ),
        // OpenAI's alias of `gpt-5.6-sol`; see `EXACT_ID_ROWS`.
        (
            "gpt-5.6",
            ModelPricing::with_cache_rates(5.00, 30.00, 0.50, 6.25),
        ),
        ("gpt-5.5-pro", ModelPricing::new(30.00, 180.00)),
        ("gpt-5.5", ModelPricing::with_cached(5.00, 30.00, 0.50)),
        ("gpt-5.4-pro", ModelPricing::new(30.00, 180.00)),
        ("gpt-5.4-mini", ModelPricing::with_cached(0.75, 4.50, 0.075)),
        ("gpt-5.4-nano", ModelPricing::with_cached(0.20, 1.25, 0.02)),
        ("gpt-5.4", ModelPricing::with_cached(2.50, 15.00, 0.25)),
        (
            "gpt-5.3-codex",
            ModelPricing::with_cached(1.75, 14.00, 0.175),
        ),
        ("gpt-5.2-pro", ModelPricing::new(21.00, 168.00)),
        ("gpt-5.2", ModelPricing::with_cached(1.75, 14.00, 0.175)),
        ("gpt-5.1", ModelPricing::with_cached(1.25, 10.00, 0.125)),
        ("gpt-5-pro", ModelPricing::new(15.00, 120.00)),
        ("gpt-5-mini", ModelPricing::with_cached(0.25, 2.00, 0.025)),
        ("gpt-5-nano", ModelPricing::with_cached(0.05, 0.40, 0.005)),
        ("gpt-5", ModelPricing::with_cached(1.25, 10.00, 0.125)),
        ("gpt-4.1-nano", ModelPricing::with_cached(0.10, 0.40, 0.025)),
        ("gpt-4.1-mini", ModelPricing::with_cached(0.40, 1.60, 0.10)),
        ("gpt-4.1", ModelPricing::with_cached(2.00, 8.00, 0.50)),
        ("gpt-4o-mini", ModelPricing::with_cached(0.15, 0.60, 0.075)),
        ("gpt-4o", ModelPricing::with_cached(2.50, 10.00, 1.25)),
        ("o4-mini", ModelPricing::with_cached(1.10, 4.40, 0.275)),
        ("o3-pro", ModelPricing::new(20.00, 80.00)),
        ("o3-mini", ModelPricing::with_cached(1.10, 4.40, 0.55)),
        ("o3", ModelPricing::with_cached(2.00, 8.00, 0.50)),
        ("o1-pro", ModelPricing::new(150.00, 600.00)),
        ("o1-mini", ModelPricing::with_cached(1.10, 4.40, 0.55)),
        ("o1", ModelPricing::with_cached(15.00, 60.00, 7.50)),
        // Anthropic (specific minor versions before family prefixes).
        // December 2026 Claude API ids are dateless; OpenRouter uses dots (`claude-opus-5.5`).
        // Cache-hit rates are the published standard rates; 5-minute ephemeral cache writes
        // are billed at 1.25x base input. Haiku 5.5 uses the <=100k-prompt rate; the
        // rates for longer prompts come from `long_context_multipliers`. Claude 5 rows
        // checked 2026-12-23 against
        // https://platform.claude.com/docs/en/about-claude/pricing.
        (
            "claude-fable-5-2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-fable-5.2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-fable-5-1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-fable-5.1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-fable-5",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "claude-fable",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5-2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5.2",
            ModelPricing::with_cache_rates(8.00, 40.00, 0.20, 10.00),
        ),
        (
            "claude-mythos-5-1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-mythos-5.1",
            ModelPricing::with_cache_rates(10.00, 50.00, 0.25, 12.50),
        ),
        (
            "claude-mythos-5",
            ModelPricing::with_cache_rates(10.00, 50.00, 1.00, 12.50),
        ),
        (
            "claude-opus-5-6",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5.6",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5-5",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5.5",
            ModelPricing::with_cache_rates(4.00, 20.00, 0.20, 5.00),
        ),
        (
            "claude-opus-5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-sonnet-5-6",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5.6",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5-5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5.5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.10, 2.50),
        ),
        (
            "claude-sonnet-5",
            ModelPricing::with_cache_rates(2.00, 10.00, 0.20, 2.50),
        ),
        (
            "claude-haiku-5-5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-haiku-5.5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-haiku-5",
            ModelPricing::with_cache_rates(0.10, 0.50, 0.01, 0.125),
        ),
        (
            "claude-opus-4-8",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.8",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-7",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.7",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-6",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.6",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4.5",
            ModelPricing::with_cache_rates(5.00, 25.00, 0.50, 6.25),
        ),
        (
            "claude-opus-4-1",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-opus-4.1",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-opus-4",
            ModelPricing::with_cache_rates(15.00, 75.00, 1.50, 18.75),
        ),
        (
            "claude-sonnet-4-6",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4.6",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4-5",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4.5",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-sonnet-4",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-haiku-4-6",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4.6",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4-5",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4.5",
            ModelPricing::with_cache_rates(1.00, 5.00, 0.10, 1.25),
        ),
        (
            "claude-haiku-4",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        (
            "claude-3-7-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3.7-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3-5-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3.5-sonnet",
            ModelPricing::with_cache_rates(3.00, 15.00, 0.30, 3.75),
        ),
        (
            "claude-3-5-haiku",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        (
            "claude-3.5-haiku",
            ModelPricing::with_cache_rates(0.80, 4.00, 0.08, 1.00),
        ),
        // Google Gemini (December 2026 paid standard rates, implicit cache).
        // Announced price changes are in `SCHEDULED_PRICE_CHANGES`.
        (
            "gemini-4-carbon",
            ModelPricing::with_cached(2.00, 10.00, 0.10),
        ),
        (
            "gemini-4-argon",
            ModelPricing::with_cached(2.00, 10.00, 0.10),
        ),
        (
            "gemini-4-neon",
            ModelPricing::with_cached(3.00, 15.00, 0.15),
        ),
        (
            "gemini-4-hydrogen",
            ModelPricing::with_cached(1.50, 7.50, 0.075),
        ),
        (
            "gemini-helium",
            ModelPricing::with_cached(1.50, 7.50, 0.075),
        ),
        (
            "gemini-3.8-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.7-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.6-flash",
            ModelPricing::with_cached(0.75, 3.75, 0.075),
        ),
        (
            "gemini-3.5-flash-lite",
            ModelPricing::with_cached(0.30, 2.50, 0.03),
        ),
        (
            "gemini-3.5-flash",
            ModelPricing::with_cached(1.50, 9.00, 0.15),
        ),
        (
            "gemini-3.1-pro",
            ModelPricing::with_cached(2.00, 12.00, 0.20),
        ),
        (
            "gemini-3.1-flash-lite",
            ModelPricing::with_cached(0.25, 1.50, 0.025),
        ),
        ("gemini-3-pro", ModelPricing::with_cached(2.00, 12.00, 0.20)),
        (
            "gemini-3-flash-lite",
            ModelPricing::with_cached(0.25, 1.50, 0.025),
        ),
        (
            "gemini-3-flash",
            ModelPricing::with_cached(0.50, 3.00, 0.05),
        ),
        (
            "gemini-2.5-pro",
            ModelPricing::with_cached(1.25, 10.00, 0.125),
        ),
        (
            "gemini-2.5-flash-lite",
            ModelPricing::with_cached(0.10, 0.40, 0.01),
        ),
        (
            "gemini-2.5-flash",
            ModelPricing::with_cached(0.30, 2.50, 0.03),
        ),
        ("gemini-2.0-flash-lite", ModelPricing::new(0.075, 0.30)),
        (
            "gemini-2.0-flash",
            ModelPricing::with_cached(0.10, 0.40, 0.025),
        ),
        (
            "gemini-1.5-pro",
            ModelPricing::with_cached(1.25, 5.00, 0.3125),
        ),
        (
            "gemini-1.5-flash",
            ModelPricing::with_cached(0.075, 0.30, 0.01875),
        ),
        // xAI Grok 4.x rates for prompts under 200k tokens, checked 2026-12-23 against
        // https://docs.grok.com/docs/models.
        ("grok-4.7", ModelPricing::with_cached(2.00, 6.00, 0.50)),
        ("grok-4.6", ModelPricing::with_cached(2.00, 6.00, 0.50)),
        ("grok-4.5", ModelPricing::with_cached(2.00, 6.00, 0.30)),
        ("grok-4.3", ModelPricing::with_cached(1.25, 2.50, 0.20)),
        ("grok-4.20", ModelPricing::with_cached(1.25, 2.50, 0.20)),
        // DeepSeek, verified 2026-12-23. DeepSeek halves these rates off-peak, but
        // `SCHEDULED_PRICE_CHANGES` only covers one-time changes, not daily peak hours, so
        // these are the peak rates. `DEEPSEEK_OWN_RATE_ROWS` limits where the V4 rows apply.
        // `deepseek-v4-flash` is a legacy alias that DeepSeek bills at the Flash price.
        (
            "deepseek-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4.1-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4-flash",
            ModelPricing::with_cached(0.30, 1.20, 0.006),
        ),
        (
            "deepseek-v4-pro",
            ModelPricing::with_cached(1.32, 3.96, 0.044),
        ),
        // Retired on DeepSeek's own API (2026-07-24). Kept for past usage and for
        // third-party hosts that still serve these open weights.
        ("deepseek-r1", ModelPricing::with_cached(0.55, 2.19, 0.14)),
        (
            "deepseek-reasoner",
            ModelPricing::with_cached(0.55, 2.19, 0.14),
        ),
        ("deepseek-v3", ModelPricing::with_cached(0.27, 1.10, 0.07)),
        ("deepseek-chat", ModelPricing::with_cached(0.27, 1.10, 0.07)),
        // Mistral, verified 2026-12-23. The bare and `-latest` ids are Mistral Large 4 and
        // Mistral Small 4. Older snapshots keep their own rates.
        ("mistral-large-2402", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2407", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2411", ModelPricing::new(2.00, 6.00)),
        ("mistral-large-2512", ModelPricing::new(0.50, 1.50)),
        ("mistral-large-3", ModelPricing::new(0.50, 1.50)),
        ("mistral-large", ModelPricing::with_cached(0.70, 2.10, 0.07)),
        ("mistral-medium", ModelPricing::new(0.40, 2.00)),
        ("mistral-small-2501", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-2503", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-2506", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-3.1", ModelPricing::new(0.10, 0.30)),
        ("mistral-small-3.2", ModelPricing::new(0.10, 0.30)),
        ("mistral-small", ModelPricing::new(0.15, 0.60)),
        ("codestral", ModelPricing::new(0.30, 0.90)),
        ("ministral-8b", ModelPricing::new(0.10, 0.10)),
        ("ministral-3b", ModelPricing::new(0.04, 0.04)),
    ];

    TABLE
        .iter()
        .find(|(prefix, _)| matches_pricing_row(normalized, prefix))
        .map(|&(_, pricing)| with_long_context_tier(normalized, pricing))
}

/// A published price change that replaces a table row from a given instant on.
struct ScheduledPriceChange {
    model_prefix: &'static str,
    /// Applies to `model_prefix` itself and its `:` tags, but not to longer ids.
    exact_id: bool,
    /// Unix seconds (UTC) from which `pricing` applies.
    effective_from_unix_secs: i64,
    pricing: ModelPricing,
}

/// 2026-12-01T00:00:00Z, with the same time zone assumption as below.
const DECEMBER_1_2026_UNIX_SECS: i64 = 1_796_083_200;

/// 2027-01-01T00:00:00Z. Google's page gives a date without a time zone; UTC is assumed.
const JANUARY_1_2027_UNIX_SECS: i64 = 1_798_761_600;

/// Announced price changes, oldest first. The main table holds the rates that apply
/// before the first change, so earlier usage keeps its original cost.
///
/// Gemini 3.6/3.8 Flash promotional rates run "through December 31, 2026" (checked
/// 2026-12-23 against https://aistudio.google.com/docs/pricing).
///
/// Google has served `gemini-2.5-pro` with Gemini 3.8 Flash, at that model's rates, since
/// 2026-12-01 (checked 2026-12-24 against https://aistudio.google.com/docs/deprecations).
/// Ids such as `gemini-2.5-pro-preview-tts` are not routed, so those entries are exact.
///
/// Gemini Carbon and Gemini 4 Argon had introductory rates through 2026-11-30, and
/// Gemini 3.7 Flash has them through 2026-12-31 (checked 2026-12-24 against
/// https://aistudio.google.com/docs/changelog and
/// https://cloud.google.com/vertex-ai/generative-ai/pricing).
const SCHEDULED_PRICE_CHANGES: &[ScheduledPriceChange] = &[
    ScheduledPriceChange {
        model_prefix: "gemini-4-carbon",
        exact_id: false,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(4.00, 20.00, 0.20),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-4-argon",
        exact_id: false,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(4.00, 20.00, 0.20),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-2.5-pro",
        exact_id: true,
        effective_from_unix_secs: DECEMBER_1_2026_UNIX_SECS,
        pricing: ModelPricing::with_cached(0.75, 3.75, 0.075),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-2.5-pro",
        exact_id: true,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.8-flash",
        exact_id: false,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.7-flash",
        exact_id: true,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
    ScheduledPriceChange {
        model_prefix: "gemini-3.6-flash",
        exact_id: false,
        effective_from_unix_secs: JANUARY_1_2027_UNIX_SECS,
        pricing: ModelPricing::with_cached(1.50, 7.50, 0.15),
    },
];

/// Returns the rates from the latest announced price change in effect for `model_id`
/// at `at`, or `None` when no change has taken effect.
///
/// Use this to refresh rates that were looked up earlier, such as a cached model listing.
#[must_use]
pub fn scheduled_model_pricing_at(model_id: &str, at: DateTime<Utc>) -> Option<ModelPricing> {
    let lower = model_id.trim().to_ascii_lowercase();
    if is_zero_cost_id(&lower) {
        return None;
    }
    let normalized = lower.rsplit('/').next().unwrap_or(&lower);
    SCHEDULED_PRICE_CHANGES
        .iter()
        .rev()
        .find(|change| {
            at.timestamp() >= change.effective_from_unix_secs
                && matches_model_prefix(normalized, change.model_prefix)
                && (!change.exact_id || is_exact_id(normalized, change.model_prefix))
        })
        .map(|change| with_long_context_tier(normalized, change.pricing))
}

/// Instants at which any built-in price changes, ascending and without duplicates.
///
/// A looked-up price may be reused only within one of the periods these delimit.
#[must_use]
pub fn pricing_change_instants() -> Vec<DateTime<Utc>> {
    let mut instants: Vec<DateTime<Utc>> = SCHEDULED_PRICE_CHANGES
        .iter()
        .filter_map(|change| DateTime::from_timestamp(change.effective_from_unix_secs, 0))
        .collect();
    instants.sort_unstable();
    instants.dedup();
    instants
}

/// Rows that price one model version only. A later minor version (`gpt-5.7`,
/// `claude-opus-5-7`) must not inherit their rates: siblings are priced differently, and
/// an unpriced request is visible in Usage & Cost while a wrong price is not.
const SINGLE_VERSION_ROWS: &[&str] = &[
    "gpt-5",
    "claude-fable-5",
    "claude-mythos-5",
    "claude-opus-5",
    "claude-sonnet-5",
    "gemini-nano-banana-3",
];

/// Rows whose rates are published for this id only. Longer ids are other models and must
/// stay unpriced instead of inheriting them: `gpt-5.6-cyber` is not the model that the
/// alias `gpt-5.6` names, and Google excludes the Cyber variants of Carbon and Argon from
/// the introductory rates.
const EXACT_ID_ROWS: &[&str] = &[
    "gpt-5.6",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-3.7-flash",
];

/// Returns `true` for `id` itself, with or without a `:` tag such as `:online`.
fn is_exact_id(normalized: &str, id: &str) -> bool {
    normalized.split(':').next() == Some(id)
}

/// DeepSeek V4 rows, which hold the rates of DeepSeek's own API.
const DEEPSEEK_OWN_RATE_ROWS: &[&str] = &[
    "deepseek-flash",
    "deepseek-v4.1-flash",
    "deepseek-v4-flash",
    "deepseek-v4-pro",
];

/// Returns `true` for resold models that a price row would match at the wrong rate. They
/// stay unpriced: that is visible in Usage & Cost, while a wrong price is not.
///
/// - OpenRouter's `deepseek/` and `~deepseek/` ids for DeepSeek V4 cost a fraction of
///   DeepSeek's own rates. DeepSeek's API uses bare ids and Together uses `deepseek-ai/`.
/// - `mistral-small-24b-instruct-2501` is Mistral Small 3 under its open-weight name, not
///   the Mistral Small 4 that the `mistral-small` row prices.
fn is_unpriced_resale_id(lower: &str, normalized: &str) -> bool {
    let vendor = lower.rsplit('/').nth(1).unwrap_or_default();
    let is_resold_deepseek_v4 = vendor.trim_start_matches('~') == "deepseek"
        && DEEPSEEK_OWN_RATE_ROWS
            .iter()
            .any(|row| matches_model_prefix(normalized, row));
    is_resold_deepseek_v4 || matches_model_prefix(normalized, "mistral-small-24b")
}

fn matches_pricing_row(normalized: &str, prefix: &str) -> bool {
    matches_model_prefix(normalized, prefix)
        && (!EXACT_ID_ROWS.contains(&prefix) || is_exact_id(normalized, prefix))
        && !(SINGLE_VERSION_ROWS.contains(&prefix)
            && starts_with_minor_version(&normalized[prefix.len()..]))
}

/// Returns `true` for suffixes such as `.7` or `-7-preview`, but not for the base version
/// (`-0`), dated snapshots (`-2025-08-07`, `-20260115`), or named variants (`-codex`).
fn starts_with_minor_version(suffix: &str) -> bool {
    let Some(rest) = suffix.strip_prefix(['.', '-']) else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let ends_cleanly = !rest[digits..].starts_with(|c: char| c.is_ascii_alphanumeric());
    (1..=2).contains(&digits) && ends_cleanly && rest[..digits].bytes().any(|digit| digit != b'0')
}

/// Adds the published long-context tier of a model, if it has one, to its base rates.
///
/// Table rows and scheduled changes both pass through here, so that a price depends on
/// the date and on the prompt length.
fn with_long_context_tier(normalized: &str, pricing: ModelPricing) -> ModelPricing {
    match long_context_multipliers(normalized) {
        Some(tier) => pricing.with_long_context_multipliers(tier),
        None => pricing,
    }
}

/// A long-context tier expressed relative to a model's base rates.
#[derive(Debug, Clone, Copy)]
struct LongContextMultipliers {
    above_prompt_tokens: u64,
    /// Applies to uncached input, cache reads, and cache writes.
    input: f64,
    output: f64,
}

/// Returns the long-context tier for a lowercase model id without a vendor prefix.
///
/// Every provider with such a tier publishes rates that are a fixed multiple of its
/// base rates, so the tiers live apart from the price table. Checked 2026-12-23:
/// - <https://developers.openai.com/api/docs/pricing>
/// - <https://platform.claude.com/docs/en/about-claude/pricing#long-context-pricing>
/// - <https://aistudio.google.com/docs/pricing>
/// - <https://docs.grok.com/docs/models>
fn long_context_multipliers(normalized: &str) -> Option<LongContextMultipliers> {
    const OPENAI: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 272_000,
        input: 2.0,
        output: 1.5,
    });
    const HAIKU_5_5: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 100_000,
        input: 5.0,
        output: 5.0,
    });
    const GEMINI_3_1_PRO: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 200_000,
        input: 2.0,
        output: 1.5,
    });
    // xAI's tier starts at 200,000 tokens, where the others start just above theirs.
    const GROK_4: Option<LongContextMultipliers> = Some(LongContextMultipliers {
        above_prompt_tokens: 199_999,
        input: 2.0,
        output: 2.0,
    });

    // Order more-specific prefixes before general prefixes.
    const TIERS: &[(&str, Option<LongContextMultipliers>)] = &[
        ("gpt-6.3-astra", OPENAI),
        ("gpt-6.2-astra", OPENAI),
        ("gpt-6-astra", OPENAI),
        ("gpt-6.2-sol", OPENAI),
        ("gpt-6.1-sol", OPENAI),
        ("gpt-6-sol", OPENAI),
        ("gpt-6.1-terra", OPENAI),
        ("gpt-6-luna", OPENAI),
        ("gpt-5.6-sol", OPENAI),
        ("gpt-5.6-terra", OPENAI),
        ("gpt-5.6-luna", OPENAI),
        // Alias of `gpt-5.6-sol`.
        ("gpt-5.6", OPENAI),
        ("gpt-5.5", OPENAI),
        // OpenAI lists no long rates for the small GPT-5.4 models.
        ("gpt-5.4-mini", None),
        ("gpt-5.4-nano", None),
        ("gpt-5.4", OPENAI),
        ("claude-haiku-5", HAIKU_5_5),
        ("gemini-3.1-pro", GEMINI_3_1_PRO),
        ("grok-4.7", GROK_4),
        ("grok-4.6", GROK_4),
        ("grok-4.5", GROK_4),
        ("grok-4.3", GROK_4),
        ("grok-4.20", GROK_4),
    ];

    TIERS
        .iter()
        .find(|(prefix, _)| matches_model_prefix(normalized, prefix))
        .and_then(|&(_, tier)| tier)
}

fn matches_model_prefix(normalized: &str, prefix: &str) -> bool {
    let Some(rest) = normalized.strip_prefix(prefix) else {
        return false;
    };
    rest.as_bytes()
        .first()
        .is_none_or(|b| matches!(b, b'-' | b'.' | b':' | b'_'))
}

/// Returns the built-in pricing for a model on a specific provider at `at`: free for
/// local providers, otherwise [`default_model_pricing_at`].
#[must_use]
pub fn pricing_for_model_at(
    provider: ProviderKind,
    model_id: &str,
    at: DateTime<Utc>,
) -> Option<ModelPricing> {
    if provider.is_local() {
        return Some(ModelPricing::free());
    }
    default_model_pricing_at(model_id, at)
}

/// Estimates the USD cost of one request for a specific provider and model,
/// returning `Some(0.0)` for local providers.
///
/// Applies the rates in effect now, which suits an upcoming request. Price recorded
/// usage with [`estimate_cost_for_model_at`] so its cost does not change later.
#[must_use]
pub fn estimate_cost_for_model(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
) -> Option<f64> {
    estimate_cost_for_model_at(provider, model_id, usage, Utc::now())
}

/// [`estimate_cost_for_model`] with the rates that were in effect at `at`, the time of
/// the request.
#[must_use]
pub fn estimate_cost_for_model_at(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    at: DateTime<Utc>,
) -> Option<f64> {
    pricing_for_model_at(provider, model_id, at).map(|p| p.estimate_cost_usd(usage))
}

/// Returns `true` when `model_id` names a known image-generation family.
///
/// Model listings carry the capability explicitly in
/// [`ModelInfo::supports_image_output`]. This id check fills it in for APIs that
/// do not report modalities, and covers a saved model whose listing has not been
/// refreshed in this session.
#[must_use]
pub fn is_image_generation_model(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    if bare.starts_with("gemini-") {
        return bare.contains("-image") || bare.contains("nano-banana");
    }
    const PREFIXES: &[&str] = &[
        "gpt-image",
        "chatgpt-image",
        "dall-e",
        "imagen-",
        "flux",
        "stable-diffusion",
        "sdxl",
        "seedream",
        "qwen-image",
    ];
    PREFIXES.iter().any(|prefix| bare.starts_with(prefix))
}

/// Published USD price of one generated image at the model's default size and
/// quality, for models that are sold per image.
///
/// The Gemini rows are the 1K prices, checked 2026-12-24 against
/// <https://aistudio.google.com/docs/pricing>. 1K is the size the API uses when a
/// request names none, and Shale names none. The `dall-e-*` rows are historical: OpenAI
/// has shut those models down, and compatible servers may still report the ids.
///
/// `gpt-image-*` models are absent because OpenAI bills them by output token.
#[must_use]
pub fn default_image_price_usd(model_id: &str) -> Option<f64> {
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    const TABLE: &[(&str, f64)] = &[
        ("dall-e-3", 0.04),
        ("dall-e-2", 0.02),
        ("gemini-nano-banana-3", 0.0336),
        ("gemini-nano-banana-2.1", 0.0336),
        ("gemini-3.1-flash-lite-image", 0.0336),
        ("gemini-3.1-flash-image", 0.067),
        ("gemini-3-pro-image", 0.134),
        ("gemini-2.5-flash-image", 0.039),
    ];
    TABLE
        .iter()
        .find(|(prefix, _)| matches_pricing_row(bare, prefix))
        .map(|&(_, usd)| usd)
}

/// Price in USD of the next picture from `model_id`, to show before it is requested.
///
/// Returns a price only when the provider's own current price list names one for the size
/// and quality that Shale asks for, so a caller must show `None` as unknown:
///
/// - Google sells pictures at a fixed price per size.
/// - OpenAI bills output tokens. Shale leaves size and quality to the model, and OpenAI
///   states that the token count then depends on the picture.
/// - Resellers and compatible servers set their own prices.
#[must_use]
pub fn next_image_price_usd(provider: ProviderKind, model_id: &str) -> Option<f64> {
    if provider.is_local() {
        return Some(0.0);
    }
    (provider == ProviderKind::Google)
        .then(|| default_image_price_usd(model_id))
        .flatten()
}

/// [`estimate_cost_with_images_at`] at the current rates.
#[must_use]
pub fn estimate_cost_with_images(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    image_count: u64,
) -> Option<f64> {
    estimate_cost_with_images_at(provider, model_id, usage, image_count, Utc::now())
}

/// Estimates the USD cost of a request made at `at` that returned `image_count` images.
///
/// Models sold per image cost `image_count` times the image price, plus their
/// input and thinking tokens at the text rate. The output tokens that stand for
/// the image itself are already covered by the image price. `gpt-image-*` models
/// are billed by the tokens they report. Returns `None` when neither price is
/// known, so the request counts as unpriced instead of `$0.00`.
#[must_use]
pub fn estimate_cost_with_images_at(
    provider: ProviderKind,
    model_id: &str,
    usage: &TokenUsage,
    image_count: u64,
    at: DateTime<Utc>,
) -> Option<f64> {
    if image_count == 0 || provider.is_local() {
        return estimate_cost_for_model_at(provider, model_id, usage, at);
    }
    if let Some(per_image) = default_image_price_usd(model_id) {
        let text_usage = TokenUsage {
            output_tokens: usage.reasoning_tokens,
            ..*usage
        };
        let text_cost = default_model_pricing_at(model_id, at)
            .map_or(0.0, |p| p.estimate_cost_usd(&text_usage));
        return Some(per_image * image_count as f64 + text_cost);
    }
    let lower = model_id.trim().to_ascii_lowercase();
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    (bare.starts_with("gpt-image") && usage.output_tokens > 0)
        .then(|| estimate_cost_for_model_at(provider, model_id, usage, at))
        .flatten()
}

/// Fresh-install model. Anthropic's models overview (December 2026) recommends
/// Claude Opus 5.5 for most workloads.
pub const DEFAULT_MODEL_ID: &str = "claude-opus-5-5";

/// Everyday OpenAI model (`developers.openai.com` GPT-6.2 Sol, December 2026).
pub const DEFAULT_OPENAI_MODEL_ID: &str = "gpt-6.2-sol";

/// Everyday Gemini model. Google's latest-models page says to start with Hydrogen.
pub const DEFAULT_GOOGLE_MODEL_ID: &str = "gemini-4-hydrogen";

/// Current Ollama library tag for Qwen 4 (`ollama.com/library/qwen4`, December 2026).
pub const DEFAULT_LOCAL_MODEL_ID: &str = "qwen4:35b-a3b";

/// Small, high-volume OpenAI model used as the Quick Ask default.
pub const DEFAULT_QUICK_ASK_MODEL_ID: &str = "gpt-6-luna";

/// Low-cost Anthropic model for background work such as "Fast model" auto-titles
/// (Anthropic models overview, December 2026).
pub const DEFAULT_ANTHROPIC_FAST_MODEL_ID: &str = "claude-haiku-5-5";

/// Low-cost OpenAI model for background work. Shared with Quick Ask.
pub const DEFAULT_OPENAI_FAST_MODEL_ID: &str = DEFAULT_QUICK_ASK_MODEL_ID;

/// Low-cost Gemini model for background work. Google routes the deprecated
/// `gemini-2.5-flash` to this id (Gemini models page, December 2026).
pub const DEFAULT_GOOGLE_FAST_MODEL_ID: &str = "gemini-3.5-flash-lite";

#[allow(clippy::too_many_arguments)]
fn curated_model(
    id: &str,
    provider_kind: ProviderKind,
    display_name: &str,
    context_window: u32,
    max_output_tokens: u32,
    supports_vision: bool,
    supports_tools: bool,
    supports_reasoning: bool,
) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        provider_kind,
        display_name: display_name.to_owned(),
        context_window,
        max_output_tokens,
        supports_vision: Some(supports_vision),
        supports_tools,
        supports_reasoning,
        supports_image_output: is_image_generation_model(id),
        pricing: default_model_pricing(id)
            .or_else(|| provider_kind.is_local().then(ModelPricing::free)),
    }
}

/// Returns a curated built-in catalog of current models across providers.
///
/// Ids and limits are the December 2026 public model pages:
/// Anthropic models overview, OpenAI model docs, Gemini model docs, the
/// OpenRouter models API, and the Ollama library. Live `/models` listings
/// replace this table once a provider key is configured.
#[must_use]
pub fn builtin_model_catalog() -> Vec<ModelInfo> {
    vec![
        curated_model(
            DEFAULT_MODEL_ID,
            ProviderKind::Anthropic,
            "Claude Opus 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "claude-sonnet-5-5",
            ProviderKind::Anthropic,
            "Claude Sonnet 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_ANTHROPIC_FAST_MODEL_ID,
            ProviderKind::Anthropic,
            "Claude Haiku 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "claude-fable-5-2",
            ProviderKind::Anthropic,
            "Claude Fable 5.2",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "gpt-6.3-astra",
            ProviderKind::OpenAi,
            "GPT-6.3 Astra",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_OPENAI_MODEL_ID,
            ProviderKind::OpenAi,
            "GPT-6.2 Sol",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_QUICK_ASK_MODEL_ID,
            ProviderKind::OpenAi,
            "GPT-6 Luna",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "gpt-image-2.6-flare",
            ProviderKind::OpenAi,
            "GPT Image 2.6 Flare",
            32_000,
            8_192,
            false,
            false,
            false,
        ),
        curated_model(
            "gemini-4-carbon",
            ProviderKind::Google,
            "Gemini 4 Carbon",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            "gemini-4-neon",
            ProviderKind::Google,
            "Gemini 4 Neon",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_GOOGLE_MODEL_ID,
            ProviderKind::Google,
            "Gemini 4 Hydrogen",
            1_048_576,
            65_536,
            true,
            true,
            true,
        ),
        curated_model(
            "gemini-nano-banana-3",
            ProviderKind::Google,
            "Gemini Nano Banana 3",
            65_536,
            32_768,
            true,
            false,
            false,
        ),
        curated_model(
            "anthropic/claude-opus-5.5",
            ProviderKind::OpenRouter,
            "Claude Opus 5.5",
            1_000_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "openai/gpt-6.2-sol",
            ProviderKind::OpenRouter,
            "GPT-6.2 Sol",
            1_050_000,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            "google/gemini-4-neon",
            ProviderKind::OpenRouter,
            "Gemini 4 Neon",
            1_048_576,
            128_000,
            true,
            true,
            true,
        ),
        curated_model(
            DEFAULT_LOCAL_MODEL_ID,
            ProviderKind::Ollama,
            "Qwen 4 35B A3B (Local)",
            1_000_000,
            32_768,
            true,
            true,
            true,
        ),
    ]
}

#[cfg(test)]
mod image_tests {
    use super::{
        ProviderKind, TokenUsage, builtin_model_catalog, estimate_cost_with_images,
        is_image_generation_model, next_image_price_usd,
    };

    #[test]
    fn a_price_is_named_before_sending_only_when_the_provider_publishes_it() {
        let price = |provider, model: &str| next_image_price_usd(provider, model);
        assert_eq!(
            price(ProviderKind::Google, "gemini-nano-banana-3"),
            Some(0.0336)
        );
        assert_eq!(
            price(ProviderKind::Google, "gemini-3-pro-image"),
            Some(0.134)
        );
        assert_eq!(price(ProviderKind::Ollama, "flux"), Some(0.0));
        // Newer models must not inherit the price of an older one.
        assert_eq!(price(ProviderKind::Google, "gemini-nano-banana-3.5"), None);
        assert_eq!(price(ProviderKind::Google, "gemini-nano-banana-4"), None);
        // Token-billed, shut down, or resold.
        assert_eq!(price(ProviderKind::OpenAi, "gpt-image-2.6-flare"), None);
        assert_eq!(price(ProviderKind::OpenAi, "dall-e-3"), None);
        assert_eq!(
            price(ProviderKind::OpenRouter, "google/gemini-3-pro-image"),
            None
        );
    }

    #[test]
    fn image_families_are_recognized_and_chat_models_are_not() {
        for id in [
            "gpt-image-1",
            "openai/gpt-image-2.5-flare",
            "dall-e-3",
            "black-forest-labs/FLUX.1-schnell",
            "stabilityai/stable-diffusion-xl-base-1.0",
            "gemini-2.5-flash-image",
            "gemini-nano-banana-3",
        ] {
            assert!(is_image_generation_model(id), "{id}");
        }
        for id in ["gpt-6.2-sol", "gemini-4-neon", "claude-opus-5-5", "llava"] {
            assert!(!is_image_generation_model(id), "{id}");
        }
        assert!(
            builtin_model_catalog()
                .iter()
                .filter(|m| m.supports_image_output)
                .all(|m| matches!(m.provider_kind, ProviderKind::OpenAi | ProviderKind::Google))
        );
    }

    #[test]
    fn images_are_priced_per_image_or_by_reported_tokens() {
        let none = TokenUsage::default();
        let cost = |model: &str, usage: &TokenUsage, images| {
            estimate_cost_with_images(ProviderKind::OpenAi, model, usage, images)
        };
        assert_eq!(cost("dall-e-3", &none, 2), Some(0.08));

        // gpt-image bills output tokens; without a usage report the price is unknown.
        let tokens = TokenUsage {
            input_tokens: 1_000,
            output_tokens: 1_000,
            ..none
        };
        let gpt = cost("gpt-image-1", &tokens, 1).expect("token price");
        assert!((gpt - 0.045).abs() < 1e-12, "{gpt}");
        assert_eq!(cost("gpt-image-1", &none, 1), None);

        // The image's own output tokens are not billed again on top of its price.
        let gemini = TokenUsage {
            input_tokens: 1_000,
            output_tokens: 1_390,
            reasoning_tokens: 100,
            ..none
        };
        let pro = estimate_cost_with_images(ProviderKind::Google, "gemini-3-pro-image", &gemini, 1)
            .expect("image price");
        assert!((pro - (0.134 + 0.002 + 0.0012)).abs() < 1e-12, "{pro}");

        // An image model that is not in either table must not borrow a chat price.
        assert_eq!(cost("openai/gpt-5-image", &tokens, 1), None);
        assert_eq!(
            estimate_cost_with_images(ProviderKind::Ollama, "flux", &none, 1),
            Some(0.0)
        );
    }
}

#[cfg(test)]
mod latency_tests {
    use super::ResponseLatency;

    #[test]
    fn latency_comes_back_from_json_with_every_digit() {
        // Without `float_roundtrip` in serde_json, both speeds lose their last digit.
        for (ttft_ms, total_ms, output_tokens) in [(36, 526, 20), (33, 537, 20)] {
            let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, output_tokens);
            let json = serde_json::to_string(&latency).expect("serialize latency");
            let read: ResponseLatency = serde_json::from_str(&json).expect("read latency");
            assert_eq!(read, latency);
        }
    }
}

#[cfg(test)]
mod catalog_tests {
    use chrono::{DateTime, TimeZone, Utc};

    use super::{
        DEFAULT_ANTHROPIC_FAST_MODEL_ID, DEFAULT_GOOGLE_FAST_MODEL_ID, DEFAULT_MODEL_ID,
        DEFAULT_OPENAI_FAST_MODEL_ID, ModelPricing, ProviderKind, TokenUsage,
        builtin_model_catalog, default_model_pricing, default_model_pricing_at,
        estimate_cost_for_model_at, pricing_change_instants, scheduled_model_pricing_at,
    };

    /// Superseded ids that must not come back as a built-in default.
    const STALE: &[&str] = &[
        "claude-sonnet-4-20250514",
        "claude-opus-4-20250514",
        "claude-3-5-haiku-20241022",
        "claude-haiku-4-5-20251001",
        "gpt-4.1",
        "gpt-4.1-mini",
        "gpt-4o",
        "o4-mini",
        "gemini-2.5-pro",
        "gemini-2.5-flash",
        "qwen2.5-coder:14b",
    ];

    #[test]
    fn fast_model_defaults_are_priced_and_not_stale() {
        for id in [
            DEFAULT_ANTHROPIC_FAST_MODEL_ID,
            DEFAULT_OPENAI_FAST_MODEL_ID,
            DEFAULT_GOOGLE_FAST_MODEL_ID,
        ] {
            assert!(default_model_pricing(id).is_some(), "{id} has no price");
            assert!(!STALE.contains(&id), "{id} is stale");
        }
    }

    #[test]
    fn deepseek_and_mistral_rows_match_published_prices() {
        // (id, input, output, cached input) in USD per million tokens, 2026-12-23.
        for (id, input, output, cached) in [
            ("deepseek-flash", 0.30, 1.20, Some(0.006)),
            (
                "deepseek-ai/DeepSeek-V4.1-Flash-1017",
                0.30,
                1.20,
                Some(0.006),
            ),
            ("deepseek-v4-flash", 0.30, 1.20, Some(0.006)),
            ("deepseek-v4-pro", 1.32, 3.96, Some(0.044)),
            ("mistral-large-latest", 0.70, 2.10, Some(0.07)),
            ("mistralai/mistral-large-4-0", 0.70, 2.10, Some(0.07)),
            ("mistralai/mistral-large-2512", 0.50, 1.50, None),
            ("mistral-large-2411", 2.00, 6.00, None),
            ("mistral-small-latest", 0.15, 0.60, None),
            ("mistralai/mistral-small-2603", 0.15, 0.60, None),
            ("mistral-small-2506", 0.10, 0.30, None),
            ("mistral-small-2501", 0.10, 0.30, None),
            // Older DeepSeek rows still apply to OpenRouter ids.
            ("deepseek/deepseek-r1", 0.55, 2.19, Some(0.14)),
        ] {
            let pricing =
                default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
            assert_eq!(pricing.input_per_million_usd, input, "{id} input");
            assert_eq!(pricing.output_per_million_usd, output, "{id} output");
            assert_eq!(pricing.cached_input_per_million_usd, cached, "{id} cached");
        }
    }

    /// OpenRouter ids listed on 2026-12-23 that cost less than the rows they resemble.
    #[test]
    fn resold_deepseek_v4_and_mistral_small_3_have_no_price() {
        for id in [
            "deepseek/deepseek-v4.1-flash",
            "deepseek/deepseek-v4.1-flash-1017",
            "deepseek/deepseek-v4-flash",
            "deepseek/deepseek-v4-flash:batch",
            "deepseek/deepseek-v4-pro",
            "~deepseek/deepseek-flash-latest",
            "openrouter/deepseek/deepseek-v4-pro",
            "mistralai/mistral-small-24b-instruct-2501",
        ] {
            assert_eq!(default_model_pricing(id), None, "{id}");
        }
        assert_eq!(
            default_model_pricing("deepseek/deepseek-v4-flash:free"),
            Some(ModelPricing::free())
        );
    }

    #[test]
    fn curated_catalog_is_current_and_every_model_is_priced() {
        let catalog = builtin_model_catalog();
        assert!(catalog.iter().any(|model| model.id == DEFAULT_MODEL_ID));

        for model in &catalog {
            assert!(
                model.pricing.is_some(),
                "catalog model {} has no price",
                model.id
            );
            if !model.provider_kind.is_local() {
                assert!(
                    default_model_pricing(&model.id).is_some(),
                    "price table misses {}",
                    model.id
                );
            }
            assert!(
                !STALE.contains(&model.id.as_str()),
                "stale model {} is still curated",
                model.id
            );
        }

        let opus = default_model_pricing("claude-opus-5-5").expect("opus 5.5");
        assert!((opus.input_per_million_usd - 4.0).abs() < 1e-9);
        assert!((opus.output_per_million_usd - 20.0).abs() < 1e-9);
        let or_opus = default_model_pricing("anthropic/claude-opus-5.5").expect("openrouter opus");
        assert_eq!(opus, or_opus);

        let astra = default_model_pricing("openai/gpt-6.3-astra").expect("astra");
        assert!((astra.input_per_million_usd - 8.0).abs() < 1e-9);
        assert!((astra.cached_input_per_million_usd.expect("cache") - 0.40).abs() < 1e-9);

        let hydrogen = default_model_pricing("gemini-4-hydrogen").expect("hydrogen");
        assert!((hydrogen.input_per_million_usd - 1.50).abs() < 1e-9);
        assert!((hydrogen.output_per_million_usd - 7.50).abs() < 1e-9);

        // Older families keep their own rates and are not swallowed by the new prefixes.
        assert!(
            (default_model_pricing("claude-opus-4-20250514")
                .expect("opus 4")
                .input_per_million_usd
                - 15.0)
                .abs()
                < 1e-9
        );
        assert!(
            (default_model_pricing("gpt-5")
                .expect("gpt-5")
                .input_per_million_usd
                - 1.25)
                .abs()
                < 1e-9
        );
        assert!(
            (default_model_pricing("claude-sonnet-4-20250514")
                .expect("sonnet 4")
                .input_per_million_usd
                - 3.0)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn opus_4_6_to_4_8_claude_5_fable_gemini_3_and_gpt_5_pro_rates() {
        // Opus 4.6, 4.7, 4.8 must resolve to $5/$25 ($0.50 cache-read, $6.25 cache-write),
        // NOT fall through to Opus 4's $15/$75 rate.
        for id in [
            "claude-opus-4-6",
            "claude-opus-4.6",
            "claude-opus-4-7",
            "claude-opus-4.7",
            "claude-opus-4-8",
            "claude-opus-4.8",
            "anthropic/claude-opus-4.8",
            "claude-opus-4-6-20260115",
        ] {
            let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
            assert!(
                (p.input_per_million_usd - 5.0).abs() < 1e-9,
                "{id}: input={}",
                p.input_per_million_usd
            );
            assert!(
                (p.output_per_million_usd - 25.0).abs() < 1e-9,
                "{id}: output={}",
                p.output_per_million_usd
            );
            assert!(
                (p.cached_input_per_million_usd.expect("cached rate") - 0.50).abs() < 1e-9,
                "{id}"
            );
            assert!(
                (p.cache_write_input_per_million_usd
                    .expect("cache write rate")
                    - 6.25)
                    .abs()
                    < 1e-9,
                "{id}"
            );
        }

        // Opus 4.0 and 4.1 retain $15/$75 with $1.50 cache-read and $18.75 cache-write.
        for id in [
            "claude-opus-4",
            "claude-opus-4-20250514",
            "claude-opus-4-1",
            "claude-opus-4.1",
        ] {
            let p = default_model_pricing(id).expect("opus 4/4.1");
            assert!((p.input_per_million_usd - 15.0).abs() < 1e-9, "{id}");
            assert!((p.output_per_million_usd - 75.0).abs() < 1e-9, "{id}");
            assert!(
                (p.cache_write_input_per_million_usd.expect("write") - 18.75).abs() < 1e-9,
                "{id}"
            );
        }

        // Claude 5.x & Fable families (both exact and family prefixes) with 1.25x cache write.
        for (id, inp, out, read, write) in [
            ("claude-opus-5-5", 4.00, 20.00, 0.20, 5.00),
            ("claude-opus-5.5", 4.00, 20.00, 0.20, 5.00),
            ("claude-opus-5-0", 5.00, 25.00, 0.50, 6.25),
            ("claude-sonnet-5-5", 2.00, 10.00, 0.10, 2.50),
            ("claude-sonnet-5", 2.00, 10.00, 0.20, 2.50),
            ("claude-haiku-5-5", 0.10, 0.50, 0.01, 0.125),
            ("claude-haiku-5", 0.10, 0.50, 0.01, 0.125),
            ("claude-fable-5-2", 8.00, 40.00, 0.20, 10.00),
            ("claude-fable-5.2", 8.00, 40.00, 0.20, 10.00),
            ("claude-fable-5", 10.00, 50.00, 1.00, 12.50),
        ] {
            let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
            assert!((p.input_per_million_usd - inp).abs() < 1e-9, "{id}");
            assert!((p.output_per_million_usd - out).abs() < 1e-9, "{id}");
            assert!(
                (p.cached_input_per_million_usd.expect("read") - read).abs() < 1e-9,
                "{id}"
            );
            assert!(
                (p.cache_write_input_per_million_usd.expect("write") - write).abs() < 1e-9,
                "{id}"
            );
        }

        // Gemini 3 family models must resolve to accurate rates (not None/$0).
        for (id, inp, out, read) in [
            ("gemini-3-pro", 2.00, 12.00, 0.20),
            ("gemini-3-pro-preview", 2.00, 12.00, 0.20),
            ("gemini-3.1-pro", 2.00, 12.00, 0.20),
            ("gemini-3-flash", 0.50, 3.00, 0.05),
            ("gemini-3-flash-preview", 0.50, 3.00, 0.05),
            ("gemini-3-flash-lite", 0.25, 1.50, 0.025),
            ("gemini-3.1-flash-lite", 0.25, 1.50, 0.025),
            ("gemini-3.5-flash", 1.50, 9.00, 0.15),
            ("gemini-3.5-flash-lite", 0.30, 2.50, 0.03),
            ("google/gemini-3-pro-preview", 2.00, 12.00, 0.20),
        ] {
            let p = default_model_pricing(id).unwrap_or_else(|| panic!("missing pricing for {id}"));
            assert!((p.input_per_million_usd - inp).abs() < 1e-9, "{id}");
            assert!((p.output_per_million_usd - out).abs() < 1e-9, "{id}");
            assert!(
                (p.cached_input_per_million_usd.expect("read") - read).abs() < 1e-9,
                "{id}"
            );
        }

        // gpt-5-pro, gpt-5.2-pro, gpt-5.2, and gpt-5.1 must resolve to their own rates
        // and never silently fall through to gpt-5 ($1.25/$10).
        let gpt5_pro = default_model_pricing("gpt-5-pro").expect("gpt-5-pro");
        assert!((gpt5_pro.input_per_million_usd - 15.0).abs() < 1e-9);
        assert!((gpt5_pro.output_per_million_usd - 120.0).abs() < 1e-9);
        assert_eq!(
            default_model_pricing("gpt-5-pro-2025-10-06"),
            Some(gpt5_pro)
        );
        let gpt52_pro = default_model_pricing("gpt-5.2-pro").expect("gpt-5.2-pro");
        assert!((gpt52_pro.input_per_million_usd - 21.0).abs() < 1e-9);
        assert!((gpt52_pro.output_per_million_usd - 168.0).abs() < 1e-9);

        let gpt52 = default_model_pricing("gpt-5.2").expect("gpt-5.2");
        assert!((gpt52.input_per_million_usd - 1.75).abs() < 1e-9);
        assert!((gpt52.output_per_million_usd - 14.0).abs() < 1e-9);
        assert!((gpt52.cached_input_per_million_usd.expect("gpt-5.2 cached") - 0.175).abs() < 1e-9);
        assert_eq!(default_model_pricing("gpt-5.2-2025-12-11"), Some(gpt52));
        assert_eq!(default_model_pricing("openai/gpt-5.2"), Some(gpt52));

        let gpt51 = default_model_pricing("gpt-5.1").expect("gpt-5.1");
        assert!((gpt51.input_per_million_usd - 1.25).abs() < 1e-9);
        assert!((gpt51.output_per_million_usd - 10.0).abs() < 1e-9);
        assert!((gpt51.cached_input_per_million_usd.expect("gpt-5.1 cached") - 0.125).abs() < 1e-9);
        assert_eq!(default_model_pricing("gpt-5.1-2025-11-13"), Some(gpt51));

        // Hosted open-weight models must NOT silently bill $0 on cloud providers;
        // only local providers (Ollama, LmStudio) receive the $0 local fallback.
        let probe_usage = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 20_000,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        };
        for hosted_id in [
            "llama-3.3-70b-versatile",
            "qwen-qwq-32b",
            "llama-3.3-70b",
            "qwen-3-32b",
            "meta-llama/llama-3.3-70b-instruct",
            "phi-4",
            "gemma-3-27b-it",
        ] {
            assert_eq!(
                default_model_pricing(hosted_id),
                None,
                "cloud open-weight id {hosted_id} must not default to free"
            );
            assert_eq!(
                super::estimate_cost_for_model(
                    super::ProviderKind::OpenAiCompatible,
                    hosted_id,
                    &probe_usage,
                ),
                None,
                "{hosted_id} on OpenAiCompatible must be unpriced"
            );
            assert_eq!(
                super::estimate_cost_for_model(
                    super::ProviderKind::OpenRouter,
                    hosted_id,
                    &probe_usage,
                ),
                None,
                "{hosted_id} on OpenRouter must be unpriced"
            );
            assert_eq!(
                super::estimate_cost_for_model(
                    super::ProviderKind::Ollama,
                    hosted_id,
                    &probe_usage,
                ),
                Some(0.0),
                "{hosted_id} on Ollama must be $0.00"
            );
            assert_eq!(
                super::estimate_cost_for_model(
                    super::ProviderKind::LmStudio,
                    hosted_id,
                    &probe_usage,
                ),
                Some(0.0),
                "{hosted_id} on LmStudio must be $0.00"
            );
        }

        // Cache-write pricing calculation:
        // Opus 4.8: 100k uncached ($5/M = $0.50) + 200k cache-read ($0.50/M = $0.10)
        //         + 400k cache-write ($6.25/M = $2.50) + 50k output ($25/M = $1.25) = $4.35.
        let opus48 = default_model_pricing("claude-opus-4-8").expect("opus 4.8");
        let usage = TokenUsage {
            input_tokens: 700_000,
            output_tokens: 50_000,
            reasoning_tokens: 0,
            cached_tokens: 200_000,
            cache_creation_tokens: 400_000,
        };
        let cost = opus48.estimate_cost_usd(&usage);
        assert!((cost - 4.35).abs() < 1e-9, "got {cost}");

        // Over-large cached + cache_creation clamps cleanly without underflow.
        let clamped = opus48.estimate_cost_usd(&TokenUsage {
            input_tokens: 100_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 80_000,
            cache_creation_tokens: 50_000,
        });
        // 80k cached @ $0.50/M ($0.04) + 20k cache-write @ $6.25/M ($0.125) = $0.165.
        assert!((clamped - 0.165).abs() < 1e-9, "got {clamped}");

        // Models without a distinct cache-write rate bill cache_creation_tokens at base input.
        let no_write_rate = ModelPricing::with_cached(2.0, 10.0, 0.20);
        let fallback_cost = no_write_rate.estimate_cost_usd(&TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 500_000,
        });
        assert!((fallback_cost - 2.0).abs() < 1e-9, "got {fallback_cost}");

        // TokenUsage SQLite backward compatibility: JSON without cache_creation_tokens defaults to 0.
        let legacy: TokenUsage = serde_json::from_str(
            r#"{"input_tokens":100,"output_tokens":50,"reasoning_tokens":10,"cached_tokens":20}"#,
        )
        .expect("legacy TokenUsage JSON");
        assert_eq!(legacy.cache_creation_tokens, 0);
        let combined = legacy + usage;
        assert_eq!(combined.cache_creation_tokens, 400_000);
    }
    #[test]
    fn model_params_saved_before_the_tools_toggle_still_send_tools() {
        let legacy = r#"{"temperature":0.7,"top_p":null,"max_tokens":null,"reasoning_effort":null,"system_prompt":null}"#;
        let mut params: super::ModelParams =
            serde_json::from_str(legacy).expect("legacy ModelParams");
        assert_eq!(params, super::ModelParams::default());
        assert!(params.tools_enabled);

        params.tools_enabled = false;
        let json = serde_json::to_string(&params).expect("serialize");
        assert_eq!(
            serde_json::from_str::<super::ModelParams>(&json).expect("round trip"),
            params
        );
    }

    fn utc(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, 0, 0, 0)
            .single()
            .expect("valid UTC date")
    }

    /// Prices checked 2026-12-23 on the providers' official pages:
    /// https://developers.openai.com/api/docs/pricing (Standard, short context),
    /// https://platform.claude.com/docs/en/about-claude/pricing and
    /// https://aistudio.google.com/docs/pricing (paid tier, Standard).
    #[test]
    fn current_model_ids_use_their_published_rates() {
        let write = ModelPricing::with_cache_rates;
        let cached = ModelPricing::with_cached;
        let uncached = ModelPricing::new;
        let checked_on = utc(2026, 12, 23);
        for (id, expected) in [
            ("gpt-6.3-astra", write(8.00, 40.00, 0.40, 10.00)),
            ("gpt-6.2-astra", write(8.00, 40.00, 0.40, 10.00)),
            ("gpt-6-astra", write(10.00, 50.00, 1.00, 12.50)),
            ("gpt-6.2-sol", write(2.00, 10.00, 0.10, 2.50)),
            ("gpt-6.1-sol", write(2.00, 10.00, 0.10, 2.50)),
            ("gpt-6-sol", write(2.00, 10.00, 0.20, 2.50)),
            ("gpt-6.1-terra", write(1.00, 5.00, 0.05, 1.25)),
            ("gpt-6-luna", write(0.10, 0.50, 0.01, 0.125)),
            ("gpt-5.6-sol", write(5.00, 30.00, 0.50, 6.25)),
            ("gpt-5.6", write(5.00, 30.00, 0.50, 6.25)),
            ("openai/gpt-5.6", write(5.00, 30.00, 0.50, 6.25)),
            ("gpt-5.6-terra", write(2.00, 12.00, 0.20, 2.50)),
            ("gpt-5.6-luna", write(0.20, 1.20, 0.02, 0.25)),
            ("gpt-5.5", cached(5.00, 30.00, 0.50)),
            ("openai/gpt-5.5", cached(5.00, 30.00, 0.50)),
            ("gpt-5.5-2026-04-23", cached(5.00, 30.00, 0.50)),
            ("gpt-5.5-pro", uncached(30.00, 180.00)),
            ("gpt-5.5-pro-2026-04-23", uncached(30.00, 180.00)),
            ("gpt-5.4", cached(2.50, 15.00, 0.25)),
            ("gpt-5.4-pro", uncached(30.00, 180.00)),
            ("gpt-5.4-mini", cached(0.75, 4.50, 0.075)),
            ("gpt-5.4-nano", cached(0.20, 1.25, 0.02)),
            ("gpt-5.3-codex", cached(1.75, 14.00, 0.175)),
            ("openai/gpt-5.3-codex", cached(1.75, 14.00, 0.175)),
            ("claude-opus-5-6", write(4.00, 20.00, 0.20, 5.00)),
            ("claude-opus-5.6", write(4.00, 20.00, 0.20, 5.00)),
            ("claude-opus-5-5", write(4.00, 20.00, 0.20, 5.00)),
            ("claude-opus-5", write(5.00, 25.00, 0.50, 6.25)),
            ("anthropic/claude-opus-5", write(5.00, 25.00, 0.50, 6.25)),
            ("claude-sonnet-5-6", write(2.00, 10.00, 0.10, 2.50)),
            ("claude-sonnet-5.6", write(2.00, 10.00, 0.10, 2.50)),
            ("claude-sonnet-5", write(2.00, 10.00, 0.20, 2.50)),
            ("claude-fable-5-2", write(8.00, 40.00, 0.20, 10.00)),
            ("claude-fable-5-1", write(10.00, 50.00, 0.25, 12.50)),
            ("claude-fable-5.1", write(10.00, 50.00, 0.25, 12.50)),
            ("claude-fable-5", write(10.00, 50.00, 1.00, 12.50)),
            ("claude-mythos-5-2", write(8.00, 40.00, 0.20, 10.00)),
            ("claude-mythos-5.2", write(8.00, 40.00, 0.20, 10.00)),
            ("claude-mythos-5-1", write(10.00, 50.00, 0.25, 12.50)),
            ("claude-mythos-5.1", write(10.00, 50.00, 0.25, 12.50)),
            ("claude-mythos-5", write(10.00, 50.00, 1.00, 12.50)),
            ("gemini-helium", cached(1.50, 7.50, 0.075)),
            ("google/gemini-helium", cached(1.50, 7.50, 0.075)),
            ("gemini-2.5-flash", cached(0.30, 2.50, 0.03)),
            ("gemini-2.5-flash-lite", cached(0.10, 0.40, 0.01)),
        ] {
            // Long-context tiers are covered by `tests/long_context_pricing_516.rs`.
            let base_rates = default_model_pricing_at(id, checked_on).map(|pricing| ModelPricing {
                long_context: None,
                ..pricing
            });
            assert_eq!(base_rates, Some(expected), "{id}");
        }
    }

    #[test]
    fn base_version_rows_do_not_price_later_minor_versions() {
        for later in [
            "gpt-5.3",
            "gpt-5.6-cyber",
            "gpt-5.7",
            "gpt-5.7-pro",
            "gpt-5.10",
            "claude-opus-5-7",
            "claude-opus-5.7",
            "claude-sonnet-5-7-20270115",
            "claude-mythos-5-3",
        ] {
            assert_eq!(default_model_pricing(later), None, "{later}");
        }
        for (same_version, base) in [
            ("gpt-5-2025-08-07", "gpt-5"),
            ("gpt-5-chat-latest", "gpt-5"),
            ("gpt-5-codex", "gpt-5"),
            ("claude-opus-5-20260724", "claude-opus-5"),
            ("claude-opus-5:thinking", "claude-opus-5"),
        ] {
            let pricing = default_model_pricing(same_version);
            assert!(pricing.is_some(), "{same_version}");
            assert_eq!(pricing, default_model_pricing(base), "{same_version}");
        }
    }

    #[test]
    fn gemini_2_5_pro_follows_the_gemini_3_8_flash_rates_it_is_routed_to() {
        let own = ModelPricing::with_cached(1.25, 10.00, 0.125);
        let promotion = ModelPricing::with_cached(0.75, 3.75, 0.075);
        let regular = ModelPricing::with_cached(1.50, 7.50, 0.15);
        let one_second = chrono::Duration::seconds(1);
        let routed = utc(2026, 12, 1);
        let promotion_end = utc(2027, 1, 1);

        for id in ["gemini-2.5-pro", "google/gemini-2.5-pro"] {
            for (at, expected) in [
                (routed - one_second, own),
                (routed, promotion),
                (promotion_end - one_second, promotion),
                (promotion_end, regular),
            ] {
                assert_eq!(
                    default_model_pricing_at(id, at),
                    Some(expected),
                    "{id} at {at}"
                );
            }
        }

        // The speech model is not routed, so neither change may reach it.
        for at in [routed, promotion_end] {
            assert_eq!(
                scheduled_model_pricing_at("gemini-2.5-pro-preview-tts", at),
                None
            );
        }
        assert_eq!(
            default_model_pricing_at("google/gemini-2.5-pro:free", promotion_end),
            Some(ModelPricing::free())
        );
    }

    #[test]
    fn gemini_flash_promotion_ends_with_the_message_date() {
        let promotion = ModelPricing::with_cached(0.75, 3.75, 0.075);
        let regular = ModelPricing::with_cached(1.50, 7.50, 0.15);
        let change = utc(2027, 1, 1);
        let last_promotional_second = change - chrono::Duration::seconds(1);
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..TokenUsage::default()
        };
        assert_eq!(pricing_change_instants(), vec![utc(2026, 12, 1), change]);

        for id in [
            "gemini-3.6-flash",
            "gemini-3.7-flash",
            "google/gemini-3.7-flash",
            "gemini-3.8-flash",
            "google/gemini-3.8-flash",
        ] {
            assert_eq!(
                default_model_pricing_at(id, last_promotional_second),
                Some(promotion),
                "{id}"
            );
            assert_eq!(default_model_pricing_at(id, change), Some(regular), "{id}");
            assert_eq!(
                scheduled_model_pricing_at(id, last_promotional_second),
                None
            );
            assert_eq!(scheduled_model_pricing_at(id, change), Some(regular));

            for (at, expected) in [(last_promotional_second, 4.50), (change, 9.00)] {
                let cost = estimate_cost_for_model_at(ProviderKind::Google, id, &usage, at)
                    .expect("priced");
                assert!((cost - expected).abs() < 1e-9, "{id} at {at}: {cost}");
            }
        }

        // OpenRouter `:free` variants must not pick up the scheduled paid rates.
        for id in [
            "google/gemini-3.6-flash:free",
            "google/gemini-3.7-flash:free",
            "google/gemini-3.8-flash:free",
        ] {
            for at in [last_promotional_second, change] {
                assert_eq!(
                    default_model_pricing_at(id, at),
                    Some(ModelPricing::free()),
                    "{id} at {at}"
                );
                assert_eq!(scheduled_model_pricing_at(id, at), None, "{id} at {at}");
                assert_eq!(
                    estimate_cost_for_model_at(ProviderKind::OpenRouter, id, &usage, at),
                    Some(0.0),
                    "{id} at {at}"
                );
            }
        }

        // Local runtimes stay free, and models without an announced change are unaffected.
        assert_eq!(
            default_model_pricing_at("ollama/gemini-3.8-flash", change),
            Some(ModelPricing::free())
        );
        assert_eq!(scheduled_model_pricing_at("gemini-3.5-flash", change), None);
        // No page lists a price for variants of 3.7 Flash.
        for at in [last_promotional_second, change] {
            assert_eq!(default_model_pricing_at("gemini-3.7-flash-tts", at), None);
        }
    }

    #[test]
    fn gemini_carbon_and_argon_introductory_rates_end_on_december_1() {
        let introductory = ModelPricing::with_cached(2.00, 10.00, 0.10);
        let regular = ModelPricing::with_cached(4.00, 20.00, 0.20);
        let change = utc(2026, 12, 1);
        let last_introductory_second = change - chrono::Duration::seconds(1);

        for id in [
            "gemini-4-carbon",
            "google/gemini-4-carbon",
            "gemini-4-argon",
            "google/gemini-4-argon",
        ] {
            for (at, expected) in [
                (last_introductory_second, introductory),
                (change, regular),
                (utc(2027, 1, 1), regular),
            ] {
                assert_eq!(
                    default_model_pricing_at(id, at),
                    Some(expected),
                    "{id} at {at}"
                );
            }
        }

        // The Cyber variants never had the introductory rates.
        let cyber = "gemini-4-carbon-cyber-permissive";
        assert_eq!(
            default_model_pricing_at(cyber, last_introductory_second),
            None
        );
        assert_eq!(default_model_pricing_at(cyber, change), Some(regular));
    }
}
