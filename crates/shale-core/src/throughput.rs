//! Generation throughput measurement for streamed model responses.
//!
//! Throughput is *output tokens per second of the time the model was streaming them*.
//! Tokens and time must describe the same output, so [`GenerationMeter`] applies one rule:
//!
//! - When the provider reports reasoning tokens, only visible output is measured:
//!   `output_tokens - reasoning_tokens` over the span from the first text delta. This holds
//!   whether the reasoning was hidden, summarized, or streamed in full.
//! - Otherwise all output tokens are measured from the first delta of any kind, because the
//!   provider gives no way to separate reasoning from text.
//!
//! Usage that was estimated from the received text and reasoning, because the reply was
//! stopped early, is measured over all of that output.
//!
//! When a provider client holds text back until it knows whether the text is reasoning, the
//! time starts when the model began to write it, not when it was released.
//!
//! A reply that was not really streamed has no measurable rate. That is reported as "no
//! sample" instead of dividing by a tiny duration.

use std::ops::AddAssign;

use crate::provider::TokenUsage;

/// Shortest streaming span, in milliseconds, that yields a throughput figure.
///
/// Shorter spans mean that a server or proxy buffered the reply, so they measure the network
/// and not the model.
pub const MIN_GENERATION_WINDOW_MS: u64 = 50;

/// Fewest deltas that yield a throughput figure. A single delta has no duration.
const MIN_GENERATION_DELTAS: u32 = 2;

/// Output tokens together with the time the model spent streaming them.
///
/// Samples of several tool rounds add up, which leaves out the time between rounds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenerationSample {
    pub tokens: u64,
    pub streaming_ms: u64,
}

impl GenerationSample {
    /// Tokens per second, or `None` when there are no tokens or the span is below
    /// [`MIN_GENERATION_WINDOW_MS`].
    #[must_use]
    pub fn tokens_per_sec(&self) -> Option<f64> {
        (self.tokens > 0 && self.streaming_ms >= MIN_GENERATION_WINDOW_MS)
            .then(|| self.tokens as f64 * 1000.0 / self.streaming_ms as f64)
    }
}

impl AddAssign for GenerationSample {
    fn add_assign(&mut self, rhs: Self) {
        self.tokens = self.tokens.saturating_add(rhs.tokens);
        self.streaming_ms = self.streaming_ms.saturating_add(rhs.streaming_ms);
    }
}

/// Span between the first and last output of one kind.
#[derive(Debug, Clone, Copy, Default)]
struct DeltaSpan {
    first_ms: Option<u64>,
    last_ms: u64,
    deltas: u32,
}

impl DeltaSpan {
    fn record(&mut self, now_ms: u64) {
        self.first_ms.get_or_insert(now_ms);
        self.last_ms = now_ms;
        self.deltas = self.deltas.saturating_add(1);
    }

    /// Prolongs a span that already started, without starting one.
    fn extend(&mut self, now_ms: u64) {
        if self.first_ms.is_some() {
            self.record(now_ms);
        }
    }

    fn sample(&self, tokens: u64) -> Option<GenerationSample> {
        let sample = GenerationSample {
            tokens,
            streaming_ms: self.last_ms.saturating_sub(self.first_ms?),
        };
        (self.deltas >= MIN_GENERATION_DELTAS && sample.tokens_per_sec().is_some())
            .then_some(sample)
    }
}

/// Records when output arrives on one provider stream. Timestamps are milliseconds on any
/// monotonic clock, as long as every call for one meter uses the same one.
#[derive(Debug, Clone, Copy, Default)]
pub struct GenerationMeter {
    /// Text and reasoning.
    all: DeltaSpan,
    /// Text only.
    visible: DeltaSpan,
}

impl GenerationMeter {
    /// Records one non-empty delta of visible text, reasoning, or both.
    pub fn record_delta(&mut self, now_ms: u64, has_text: bool, has_reasoning: bool) {
        if has_text || has_reasoning {
            self.all.record(now_ms);
        }
        if has_text {
            self.visible.record(now_ms);
        }
    }

    /// Records that the model is writing text that is held back for now. Whether it is
    /// reasoning is not known yet, so it does not start the span of visible text.
    pub fn record_output_started(&mut self, now_ms: u64) {
        self.all.record(now_ms);
    }

    /// Records a completed tool call. Tool calls arrive whole, so the time spent generating
    /// their arguments is known only when other output came before them.
    pub fn record_tool_call(&mut self, now_ms: u64) {
        self.all.extend(now_ms);
        self.visible.extend(now_ms);
    }

    /// Time of the first text or reasoning, including text that was held back.
    #[must_use]
    pub const fn first_delta_ms(&self) -> Option<u64> {
        self.all.first_ms
    }

    /// Matches the stream's final `usage` with the time that output took, or returns `None`
    /// when the rate cannot be measured. See the module docs for the rule.
    #[must_use]
    pub fn sample(&self, usage: &TokenUsage) -> Option<GenerationSample> {
        if usage.reasoning_tokens > 0 {
            self.visible.sample(usage.visible_output_tokens())
        } else {
            self.all.sample(usage.output_tokens)
        }
    }

    /// Like [`Self::sample`], for `usage` that was estimated from the output this meter
    /// recorded. Tokens and time then cover the same text and reasoning, so nothing has to
    /// be left out, and a reply stopped while still thinking has a rate too.
    #[must_use]
    pub fn sample_estimated(&self, usage: &TokenUsage) -> Option<GenerationSample> {
        self.all.sample(usage.output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(output_tokens: u64, reasoning_tokens: u64) -> TokenUsage {
        TokenUsage {
            output_tokens,
            reasoning_tokens,
            ..TokenUsage::default()
        }
    }

    fn rate(meter: &GenerationMeter, usage: &TokenUsage) -> Option<f64> {
        meter.sample(usage).and_then(|s| s.tokens_per_sec())
    }

    #[test]
    fn buffered_replies_have_no_rate() {
        let mut one_chunk = GenerationMeter::default();
        one_chunk.record_delta(900, true, false);
        assert_eq!(one_chunk.sample(&usage(350, 0)), None);

        let mut burst = GenerationMeter::default();
        for now_ms in [900, 902, 904] {
            burst.record_delta(now_ms, true, false);
        }
        assert_eq!(burst.sample(&usage(600, 0)), None);

        burst.record_delta(900 + MIN_GENERATION_WINDOW_MS, true, false);
        assert_eq!(rate(&burst, &usage(600, 0)), Some(12_000.0));
    }

    #[test]
    fn reported_reasoning_is_left_out_of_tokens_and_time() {
        // Hidden reasoning: only text arrives, after 9 s of thinking.
        let mut hidden = GenerationMeter::default();
        hidden.record_delta(9_000, true, false);
        hidden.record_delta(10_000, true, false);
        assert_eq!(rate(&hidden, &usage(4_100, 4_000)), Some(100.0));

        // Streamed or summarized reasoning gives the same figure for the same answer.
        let mut streamed = GenerationMeter::default();
        streamed.record_delta(1_000, false, true);
        streamed.record_delta(8_000, false, true);
        streamed.record_delta(9_000, true, false);
        streamed.record_delta(10_000, true, false);
        assert_eq!(rate(&streamed, &usage(4_100, 4_000)), Some(100.0));
        assert_eq!(streamed.first_delta_ms(), Some(1_000));

        // Without a reported split, all output is measured over all streaming time.
        assert_eq!(rate(&streamed, &usage(4_500, 0)), Some(500.0));
    }

    #[test]
    fn estimated_usage_is_measured_over_text_and_reasoning() {
        let mut thinking = GenerationMeter::default();
        thinking.record_delta(1_000, false, true);
        thinking.record_delta(2_000, false, true);
        let estimated = usage(100, 100);
        assert_eq!(thinking.sample(&estimated), None);
        let sample = thinking.sample_estimated(&estimated).unwrap();
        assert_eq!(sample.tokens_per_sec(), Some(100.0));
    }

    #[test]
    fn held_back_text_is_timed_from_its_start() {
        let mut held = GenerationMeter::default();
        held.record_output_started(1_000);
        held.record_delta(3_000, true, false);
        assert_eq!(held.first_delta_ms(), Some(1_000));
        assert_eq!(rate(&held, &usage(100, 0)), Some(50.0));
        // The visible text itself arrived as one chunk.
        assert_eq!(held.sample(&usage(100, 40)), None);
    }

    #[test]
    fn tool_calls_extend_but_never_start_a_span() {
        let mut calls_only = GenerationMeter::default();
        calls_only.record_tool_call(1_000);
        calls_only.record_tool_call(2_000);
        assert_eq!(calls_only.sample(&usage(200, 0)), None);

        let mut text_then_call = GenerationMeter::default();
        text_then_call.record_delta(1_000, true, false);
        text_then_call.record_tool_call(3_000);
        assert_eq!(rate(&text_then_call, &usage(200, 0)), Some(100.0));
    }
}
