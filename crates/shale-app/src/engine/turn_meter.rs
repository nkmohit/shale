//! Latency and throughput bookkeeping for one assistant turn, which may span several
//! provider rounds with tool calls between them.

use std::time::Instant;

use shale_core::{GenerationMeter, GenerationSample, ResponseLatency, TokenUsage};

use super::turns::resolve_partial_usage;

/// Measures TTFT and total duration over the whole turn, but throughput only over the time
/// that provider rounds were streaming, so tool execution and approval waits do not count.
pub(super) struct TurnMeter {
    started: Instant,
    first_token_ms: Option<u64>,
    finished_rounds: GenerationSample,
    round: GenerationMeter,
}

impl TurnMeter {
    pub(super) fn start() -> Self {
        Self {
            started: Instant::now(),
            first_token_ms: None,
            finished_rounds: GenerationSample::default(),
            round: GenerationMeter::default(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(super) fn record_delta(&mut self, text: &str, reasoning: Option<&str>) {
        let has_text = !text.is_empty();
        let has_reasoning = reasoning.is_some_and(|r| !r.is_empty());
        let now_ms = self.elapsed_ms();
        self.round.record_delta(now_ms, has_text, has_reasoning);
        if self.first_token_ms.is_none() {
            self.first_token_ms = self.round.first_delta_ms();
        }
    }

    /// Records that all text of this round so far was reasoning.
    pub(super) fn record_text_was_reasoning(&mut self) {
        self.round.record_text_was_reasoning();
    }

    pub(super) fn record_tool_call(&mut self) {
        let now_ms = self.elapsed_ms();
        self.round.record_tool_call(now_ms);
    }

    /// A picture is output, but not streamed text, so it sets only the time to first token.
    pub(super) fn record_image(&mut self) {
        let now_ms = self.elapsed_ms();
        self.first_token_ms.get_or_insert(now_ms);
    }

    /// Ends the current provider round. A round without a measurable rate adds neither
    /// tokens nor time.
    pub(super) fn finish_round(&mut self, usage: Option<TokenUsage>) {
        let round = std::mem::take(&mut self.round);
        if let Some(sample) = usage.and_then(|u| round.sample(&u)) {
            self.finished_rounds += sample;
        }
    }

    /// Ends a round that was stopped early. When the provider has not reported its output
    /// yet, the tokens are estimated from the `text` and `reasoning` received so far.
    pub(super) fn finish_interrupted_round(
        &mut self,
        reported: Option<TokenUsage>,
        text: &str,
        reasoning: &str,
    ) {
        let resolved = resolve_partial_usage(reported, text, Some(reasoning));
        if resolved == reported {
            self.finish_round(reported);
            return;
        }
        let round = std::mem::take(&mut self.round);
        if let Some(sample) = resolved.and_then(|u| round.sample_estimated(&u)) {
            self.finished_rounds += sample;
        }
    }

    pub(super) const fn received_output(&self) -> bool {
        self.first_token_ms.is_some()
    }

    /// Output tokens and streaming time of all finished rounds.
    pub(super) const fn finished_rounds(&self) -> GenerationSample {
        self.finished_rounds
    }

    /// Latency of the turn up to now, with throughput over all finished rounds.
    pub(super) fn latency(&self) -> ResponseLatency {
        let total_ms = self.elapsed_ms();
        ResponseLatency::from_generation(
            self.first_token_ms.unwrap_or(total_ms),
            total_ms,
            Some(self.finished_rounds),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const THINKING: &str = "Let me break the problem down step by step first.";

    /// A turn whose reasoning arrived in two deltas, 60 ms or more apart.
    fn thinking_turn() -> TurnMeter {
        let mut meter = TurnMeter::start();
        meter.record_delta("", Some(THINKING));
        std::thread::sleep(Duration::from_millis(60));
        meter.record_delta("", Some(THINKING));
        meter
    }

    #[test]
    fn a_reply_stopped_while_thinking_keeps_its_speed() {
        // Anthropic reports the input early, with no output yet.
        let input_only = TokenUsage {
            input_tokens: 10,
            ..TokenUsage::default()
        };
        for reported in [None, Some(input_only)] {
            let mut meter = thinking_turn();
            meter.finish_interrupted_round(reported, "", &THINKING.repeat(2));
            let rate = meter.latency().measured_tokens_per_sec();
            assert!(rate.is_some_and(|r| r > 0.0), "{reported:?}: {rate:?}");
        }
    }

    #[test]
    fn a_stopped_reply_with_reported_reasoning_counts_only_visible_text() {
        let mut meter = thinking_turn();
        let reported = TokenUsage {
            output_tokens: 40,
            reasoning_tokens: 40,
            ..TokenUsage::default()
        };
        meter.finish_interrupted_round(Some(reported), "", &THINKING.repeat(2));
        assert_eq!(meter.latency().measured_tokens_per_sec(), None);
    }
}
