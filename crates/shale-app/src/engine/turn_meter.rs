//! Latency and throughput bookkeeping for one assistant turn, which may span several
//! provider rounds with tool calls between them.

use std::time::Instant;

use shale_core::{GenerationMeter, GenerationSample, ResponseLatency, TokenUsage};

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

    pub(super) fn record_tool_call(&mut self) {
        let now_ms = self.elapsed_ms();
        self.round.record_tool_call(now_ms);
    }

    /// Ends the current provider round. A round without a measurable rate adds neither
    /// tokens nor time.
    pub(super) fn finish_round(&mut self, usage: Option<TokenUsage>) {
        let round = std::mem::take(&mut self.round);
        if let Some(sample) = usage.and_then(|u| round.sample(&u)) {
            self.finished_rounds += sample;
        }
    }

    pub(super) const fn received_output(&self) -> bool {
        self.first_token_ms.is_some()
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
