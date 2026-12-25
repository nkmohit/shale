//! Token counts and response times of a reply.

use std::ops::{Add, AddAssign};

use serde::{Deserialize, Serialize};

use crate::throughput::GenerationSample;

/// Token consumption metrics for a model invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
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
    /// Exact USD cost billed directly by the provider (for example OpenRouter's
    /// `usage.cost`), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_cost_usd: Option<f64>,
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

    /// Provider-reported USD cost when present, finite, and non-negative.
    #[must_use]
    pub fn billed_cost_usd(&self) -> Option<f64> {
        self.provider_cost_usd
            .filter(|usd| usd.is_finite() && *usd >= 0.0)
            .map(|usd| if usd == 0.0 { 0.0 } else { usd })
    }
}

impl Add for TokenUsage {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        let provider_cost_usd = match (self.billed_cost_usd(), rhs.billed_cost_usd()) {
            (Some(a), Some(b)) => Some(a + b).filter(|sum| sum.is_finite() && *sum >= 0.0),
            _ => None,
        };
        Self {
            input_tokens: self.input_tokens.saturating_add(rhs.input_tokens),
            output_tokens: self.output_tokens.saturating_add(rhs.output_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_add(rhs.reasoning_tokens),
            cached_tokens: self.cached_tokens.saturating_add(rhs.cached_tokens),
            cache_creation_tokens: self
                .cache_creation_tokens
                .saturating_add(rhs.cache_creation_tokens),
            provider_cost_usd,
        }
    }
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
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
