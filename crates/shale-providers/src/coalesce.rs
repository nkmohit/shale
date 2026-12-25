//! Frame-coalesced stream batcher and latency/cost tracker.
//!
//! Rapid `StreamPart::Text` and `StreamPart::Reasoning` chunks are buffered and
//! emitted at most once per configurable window (default **8 ms**, matching a
//! 120 Hz frame budget). Non-text events (`ToolCall`, `Usage`, `Finish`, or
//! errors) flush any buffered text immediately so ordering is preserved and no
//! characters are ever dropped.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt};
use serde_json::Value;
use shale_core::provider::{
    ModelPricing, ProviderKind, ResponseLatency, TokenUsage, default_model_pricing,
    estimate_cost_for_model, estimate_cost_with_images,
};
use shale_core::throughput::GenerationMeter;
use shale_core::tree::Attachment;
use shale_core::web_search::WebSearchResult;

use crate::error::ProviderError;
use crate::traits::{FinishReason, PartStream, StreamPart};

/// Default coalescing window (8 ms) aligned to a 120 Hz display vsync budget.
pub const DEFAULT_COALESCE_WINDOW: Duration = Duration::from_millis(8);

/// Configuration for [`coalesce_stream`].
#[derive(Debug, Clone)]
pub struct CoalesceConfig {
    /// Maximum delay before flushing buffered text/reasoning deltas.
    pub window: Duration,
    /// Provider kind used for default cost estimation.
    pub provider_kind: ProviderKind,
    /// Model identifier used for default cost estimation.
    pub model_id: String,
    /// Optional explicit pricing (e.g. from OpenRouter's live catalog) overriding
    /// the static table in `shale-core`.
    pub pricing: Option<ModelPricing>,
    /// Monotonic timestamp when the request was initiated (for TTFT / total_ms).
    pub started_at: Instant,
    /// Set when the response extends answer text the user already sees: whether that text
    /// ends with a newline. A refusal is then set apart from it.
    pub open_text_ends_with_newline: Option<bool>,
}

impl CoalesceConfig {
    /// Creates a config with [`DEFAULT_COALESCE_WINDOW`] and `started_at = Instant::now()`.
    #[must_use]
    pub fn new(provider_kind: ProviderKind, model_id: impl Into<String>) -> Self {
        Self {
            window: DEFAULT_COALESCE_WINDOW,
            provider_kind,
            model_id: model_id.into(),
            pricing: None,
            started_at: Instant::now(),
            open_text_ends_with_newline: None,
        }
    }

    /// Sets the coalescing window duration.
    #[must_use]
    pub const fn with_window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// Sets an explicit pricing override.
    #[must_use]
    pub const fn with_pricing(mut self, pricing: Option<ModelPricing>) -> Self {
        self.pricing = pricing;
        self
    }

    /// Sets the request start timestamp used to compute TTFT and total duration.
    #[must_use]
    pub const fn with_started_at(mut self, started_at: Instant) -> Self {
        self.started_at = started_at;
        self
    }

    /// Tells the stream that its text is appended to unfinished answer text.
    #[must_use]
    pub const fn with_open_text(mut self, ends_with_newline: bool) -> Self {
        self.open_text_ends_with_newline = Some(ends_with_newline);
        self
    }
}

/// One coalesced batch of text and/or reasoning deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoalescedDelta {
    /// Concatenated visible text deltas (may be empty if only reasoning arrived).
    pub text: String,
    /// Concatenated reasoning deltas, if any arrived in this window.
    pub reasoning: Option<String>,
}

/// Final summary produced when a coalesced stream completes.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSummary {
    pub finish_reason: FinishReason,
    pub usage: Option<TokenUsage>,
    pub latency: ResponseLatency,
    pub cost_usd: Option<f64>,
}

/// Output items produced by [`coalesce_stream`].
#[derive(Debug, Clone, PartialEq)]
pub enum CoalescedEvent {
    /// A coalesced batch of text and/or reasoning deltas.
    Delta(CoalescedDelta),
    /// All text of the earlier deltas was reasoning
    /// (see [`StreamPart::TextWasReasoning`]).
    TextWasReasoning,
    /// A complete tool call (flushed immediately after any preceding text).
    ToolCall {
        provider_call_id: String,
        name: String,
        arguments: Value,
        provider_state: Option<Value>,
    },
    /// A generated image (flushed immediately after any preceding text).
    Image(Box<Attachment>),
    /// Text from the web reached the model, see [`StreamPart::WebResults`].
    WebResults,
    /// A web page cited by the provider's own server-side search.
    WebCitation(WebSearchResult),
    /// Turn-scoped replay metadata, see [`StreamPart::ReplayState`].
    ReplayState {
        provider_call_id: String,
        state: Value,
    },
    /// Token usage update (flushed immediately after any preceding text).
    Usage(TokenUsage),
    /// Stream completion with final usage, latency, and estimated USD cost.
    Finished(StreamSummary),
}

/// Boxed stream of [`CoalescedEvent`] items.
pub type CoalescedStream =
    Pin<Box<dyn Stream<Item = Result<CoalescedEvent, ProviderError>> + Send>>;

/// The end of the visible text so far, used to set a refusal apart from the answer.
#[derive(Clone, Copy)]
struct VisibleTail {
    is_refusal: bool,
    ends_with_newline: bool,
}

struct CoalesceState {
    inner: PartStream,
    config: CoalesceConfig,
    pending_text: String,
    pending_reasoning: String,
    visible_tail: Option<VisibleTail>,
    timer: Pin<Box<tokio::time::Sleep>>,
    timer_active: bool,
    ttft_ms: Option<u64>,
    generation: GenerationMeter,
    last_usage: Option<TokenUsage>,
    image_count: u64,
    ready: VecDeque<Result<CoalescedEvent, ProviderError>>,
    done: bool,
}

impl CoalesceState {
    fn has_pending(&self) -> bool {
        !self.pending_text.is_empty() || !self.pending_reasoning.is_empty()
    }

    fn elapsed_ms(&self) -> u64 {
        self.config.started_at.elapsed().as_millis() as u64
    }

    fn record_delta(&mut self, has_text: bool, has_reasoning: bool) {
        let now_ms = self.elapsed_ms();
        self.ttft_ms.get_or_insert(now_ms);
        self.generation
            .record_delta(now_ms, has_text, has_reasoning);
    }

    fn record_tool_call(&mut self) {
        let now_ms = self.elapsed_ms();
        self.ttft_ms.get_or_insert(now_ms);
        self.generation.record_tool_call(now_ms);
    }

    fn flush_pending(&mut self) {
        self.timer_active = false;
        if !self.has_pending() {
            return;
        }
        let text = std::mem::take(&mut self.pending_text);
        let reasoning = if self.pending_reasoning.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending_reasoning))
        };
        self.ready
            .push_back(Ok(CoalescedEvent::Delta(CoalescedDelta {
                text,
                reasoning,
            })));
    }

    fn arm_timer_if_needed(&mut self) {
        if !self.has_pending() {
            return;
        }
        if self.config.window.is_zero() {
            self.flush_pending();
        } else if !self.timer_active {
            self.timer
                .as_mut()
                .reset(tokio::time::Instant::now() + self.config.window);
            self.timer_active = true;
        }
    }

    fn estimate_cost(&self, usage: Option<TokenUsage>) -> Option<f64> {
        let usage = usage?;
        if let Some(cost) = usage.billed_cost_usd() {
            return Some(cost);
        }
        if self.image_count > 0 {
            // The configured pricing is a text token rate and does not cover images.
            return estimate_cost_with_images(
                self.config.provider_kind,
                &self.config.model_id,
                &usage,
                self.image_count,
            );
        }
        if let Some(pricing) = self.config.pricing {
            Some(pricing.estimate_cost_usd(&usage))
        } else {
            estimate_cost_for_model(self.config.provider_kind, &self.config.model_id, &usage)
        }
    }

    /// Adds visible text, with a paragraph break where the stream changes between answer and
    /// refusal. Providers send the two separately and put no space between them.
    fn push_visible(&mut self, text: &str, is_refusal: bool) {
        if text.is_empty() {
            return;
        }
        self.record_delta(true, false);
        if self
            .visible_tail
            .is_some_and(|tail| tail.is_refusal != is_refusal && !tail.ends_with_newline)
            && !text.starts_with('\n')
        {
            self.pending_text.push_str("\n\n");
        }
        self.pending_text.push_str(text);
        self.visible_tail = Some(VisibleTail {
            is_refusal,
            ends_with_newline: text.ends_with('\n'),
        });
        self.arm_timer_if_needed();
    }

    fn handle_item(&mut self, item: Option<Result<StreamPart, ProviderError>>) {
        match item {
            Some(Ok(StreamPart::Progress)) => {}
            Some(Ok(StreamPart::Text(s))) => self.push_visible(&s, false),
            // A refusal is what the user should read, so it joins the visible text.
            Some(Ok(StreamPart::Refusal(s))) => self.push_visible(&s, true),
            Some(Ok(StreamPart::Reasoning(s))) => {
                if !s.is_empty() {
                    self.record_delta(false, true);
                    self.pending_reasoning.push_str(&s);
                    self.arm_timer_if_needed();
                }
            }
            Some(Ok(StreamPart::TextWasReasoning)) => {
                self.generation.record_text_was_reasoning();
                self.flush_pending();
                self.visible_tail = None;
                self.ready.push_back(Ok(CoalescedEvent::TextWasReasoning));
            }
            Some(Ok(StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                provider_state,
            })) => {
                self.record_tool_call();
                self.flush_pending();
                self.ready.push_back(Ok(CoalescedEvent::ToolCall {
                    provider_call_id,
                    name,
                    arguments,
                    provider_state,
                }));
            }
            Some(Ok(StreamPart::WebResults)) => {
                self.flush_pending();
                self.ready.push_back(Ok(CoalescedEvent::WebResults));
            }
            Some(Ok(StreamPart::Image(attachment))) => {
                let now_ms = self.elapsed_ms();
                self.ttft_ms.get_or_insert(now_ms);
                self.flush_pending();
                self.image_count = self.image_count.saturating_add(1);
                self.ready.push_back(Ok(CoalescedEvent::Image(attachment)));
            }
            Some(Ok(StreamPart::WebCitation(citation))) => {
                self.flush_pending();
                self.ready
                    .push_back(Ok(CoalescedEvent::WebCitation(citation)));
            }
            Some(Ok(StreamPart::ReplayState {
                provider_call_id,
                state,
            })) => {
                self.flush_pending();
                self.ready.push_back(Ok(CoalescedEvent::ReplayState {
                    provider_call_id,
                    state,
                }));
            }
            Some(Ok(StreamPart::Usage(usage))) => {
                self.flush_pending();
                self.last_usage = Some(usage);
                self.ready.push_back(Ok(CoalescedEvent::Usage(usage)));
            }
            Some(Ok(StreamPart::Finish(reason))) => {
                self.flush_pending();
                let total_ms = self.elapsed_ms();
                let ttft_ms = self.ttft_ms.unwrap_or(total_ms).min(total_ms);
                let generation = self
                    .last_usage
                    .filter(|_| self.image_count == 0)
                    .and_then(|u| self.generation.sample(&u));
                let latency = ResponseLatency::from_generation(ttft_ms, total_ms, generation);
                let cost_usd = self.estimate_cost(self.last_usage);
                self.ready
                    .push_back(Ok(CoalescedEvent::Finished(StreamSummary {
                        finish_reason: reason,
                        usage: self.last_usage,
                        latency,
                        cost_usd,
                    })));
                self.done = true;
            }
            Some(Err(err)) => {
                self.flush_pending();
                self.ready.push_back(Err(err));
                self.done = true;
            }
            None => {
                self.flush_pending();
                self.done = true;
            }
        }
    }
}

/// Wraps a [`PartStream`] in a frame-coalescing batcher that computes exact
/// [`ResponseLatency`] and `cost_usd`.
pub fn coalesce_stream(inner: PartStream, mut config: CoalesceConfig) -> CoalescedStream {
    // Fix the rates when the request starts, so a price change during a long stream does
    // not apply to a request made before it.
    if config.pricing.is_none() && !config.provider_kind.is_local() {
        config.pricing = default_model_pricing(&config.model_id);
    }
    let visible_tail = config
        .open_text_ends_with_newline
        .map(|ends_with_newline| VisibleTail {
            is_refusal: false,
            ends_with_newline,
        });
    let state = CoalesceState {
        inner,
        config,
        pending_text: String::new(),
        pending_reasoning: String::new(),
        visible_tail,
        timer: Box::pin(tokio::time::sleep(Duration::ZERO)),
        timer_active: false,
        ttft_ms: None,
        generation: GenerationMeter::default(),
        last_usage: None,
        image_count: 0,
        ready: VecDeque::new(),
        done: false,
    };

    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(ev) = st.ready.pop_front() {
                return Some((ev, st));
            }
            if st.done {
                return None;
            }
            if st.timer_active {
                tokio::select! {
                    biased;
                    () = &mut st.timer => {
                        st.flush_pending();
                    }
                    item = st.inner.next() => {
                        st.handle_item(item);
                    }
                }
            } else {
                let item = st.inner.next().await;
                st.handle_item(item);
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn refusal_after_answer_text_starts_a_new_paragraph() {
        let text = |s: &str| StreamPart::Text(s.to_owned());
        let refusal = |s: &str| StreamPart::Refusal(s.to_owned());
        let cases = [
            (vec![refusal("I can't "), refusal("help.")], "I can't help."),
            (
                vec![
                    text("Partial "),
                    text("answer"),
                    refusal("I can't "),
                    refusal("continue."),
                ],
                "Partial answer\n\nI can't continue.",
            ),
            (
                vec![text("Partial answer\n"), refusal("No.")],
                "Partial answer\nNo.",
            ),
        ];
        for (parts, expected) in cases {
            // With no window every part is flushed at once, so the break must not depend on
            // the answer text still being pending.
            for window in [Duration::ZERO, DEFAULT_COALESCE_WINDOW] {
                let parts = parts.clone().into_iter().map(Ok).collect::<Vec<_>>();
                let config =
                    CoalesceConfig::new(ProviderKind::OpenAi, "gpt-4.1").with_window(window);
                let visible: String =
                    coalesce_stream(Box::pin(futures::stream::iter(parts)), config)
                        .filter_map(|event| async move {
                            match event {
                                Ok(CoalescedEvent::Delta(delta)) => Some(delta.text),
                                _ => None,
                            }
                        })
                        .collect()
                        .await;
                assert_eq!(visible, expected);
            }
        }
    }

    #[tokio::test]
    async fn flushes_immediately_before_tool_call_and_computes_metrics() {
        let parts: Vec<Result<StreamPart, ProviderError>> = vec![
            Ok(StreamPart::Reasoning("think ".into())),
            Ok(StreamPart::Reasoning("more".into())),
            Ok(StreamPart::Text("Hello ".into())),
            Ok(StreamPart::Text("world".into())),
            Ok(StreamPart::ToolCall {
                provider_call_id: "call_1".into(),
                name: "fs__read".into(),
                arguments: json!({"path": "a.txt"}),
                provider_state: None,
            }),
            Ok(StreamPart::Usage(TokenUsage {
                input_tokens: 1_000,
                output_tokens: 500,
                reasoning_tokens: 100,
                cached_tokens: 0,
                cache_creation_tokens: 0,
                provider_cost_usd: None,
            })),
            Ok(StreamPart::Finish(FinishReason::ToolCalls)),
        ];
        let stream: PartStream = Box::pin(futures::stream::iter(parts));
        let cfg = CoalesceConfig::new(ProviderKind::OpenAi, "gpt-4.1")
            .with_window(Duration::from_millis(50));
        let events: Vec<CoalescedEvent> = coalesce_stream(stream, cfg)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();

        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0],
            CoalescedEvent::Delta(CoalescedDelta {
                text: "Hello world".into(),
                reasoning: Some("think more".into()),
            })
        );
        assert!(matches!(events[1], CoalescedEvent::ToolCall { .. }));
        assert!(matches!(events[2], CoalescedEvent::Usage(_)));
        match &events[3] {
            CoalescedEvent::Finished(summary) => {
                assert_eq!(summary.finish_reason, FinishReason::ToolCalls);
                assert_eq!(summary.usage.unwrap().output_tokens, 500);
                // gpt-4.1: $2/1M input + $8/1M output => 0.002 + 0.004 = 0.006
                let cost = summary.cost_usd.unwrap();
                assert!((cost - 0.006).abs() < 1e-9, "cost={cost}");
                // Everything arrived at once, so there is no generation time to measure.
                assert_eq!(summary.latency.measured_tokens_per_sec(), None);
                assert!(summary.latency.ttft_ms <= summary.latency.total_ms);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn hidden_reasoning_does_not_inflate_throughput() {
        // 4,000 hidden reasoning tokens, then 20 visible ones over at least 200 ms.
        let parts = futures::stream::iter(0..5).then(|i| async move {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(StreamPart::Text(format!("part {i} ")))
        });
        let tail = futures::stream::iter(vec![
            Ok(StreamPart::Usage(TokenUsage {
                output_tokens: 4_020,
                reasoning_tokens: 4_000,
                ..TokenUsage::default()
            })),
            Ok(StreamPart::Finish(FinishReason::Stop)),
        ]);
        let events: Vec<_> = coalesce_stream(
            Box::pin(parts.chain(tail)),
            CoalesceConfig::new(ProviderKind::OpenAi, "o4-mini"),
        )
        .collect()
        .await;
        let Some(Ok(CoalescedEvent::Finished(summary))) = events.last() else {
            panic!("expected a summary, got {events:?}");
        };
        // A slow machine can only lower the rate below 20 tokens / 200 ms.
        let rate = summary
            .latency
            .measured_tokens_per_sec()
            .expect("streamed text has a rate");
        assert!(rate <= 100.0, "rate={rate}");
    }

    /// The correction must arrive between the text it is about and the answer,
    /// even if all of them fall into one window.
    #[tokio::test]
    async fn text_was_reasoning_keeps_its_place_between_deltas() {
        let stream: PartStream = Box::pin(futures::stream::iter([
            Ok(StreamPart::Text("step 1".into())),
            Ok(StreamPart::TextWasReasoning),
            Ok(StreamPart::Text("Answer".into())),
            Ok(StreamPart::Finish(FinishReason::Stop)),
        ]));
        let cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, "deepseek-r1-0528")
            .with_window(Duration::from_secs(5));
        let events: Vec<CoalescedEvent> = coalesce_stream(stream, cfg)
            .map(Result::unwrap)
            .collect()
            .await;

        let delta = |text: &str| {
            CoalescedEvent::Delta(CoalescedDelta {
                text: text.into(),
                reasoning: None,
            })
        };
        assert_eq!(
            events[..3],
            [
                delta("step 1"),
                CoalescedEvent::TextWasReasoning,
                delta("Answer"),
            ]
        );
        assert!(matches!(events[3], CoalescedEvent::Finished(_)));
    }

    #[tokio::test]
    async fn coalesce_prefers_provider_billed_cost_over_pricing_estimates() {
        let pricing = ModelPricing::new(10.0, 20.0);
        // 1,000 input ($0.01) + 500 output ($0.01) = $0.02 when estimated.
        for (provider_cost, expected) in [
            (Some(0.00042), 0.00042),
            (Some(0.0), 0.0),
            (None, 0.02),
            (Some(f64::NAN), 0.02),
            (Some(-0.25), 0.02),
            (Some(f64::INFINITY), 0.02),
        ] {
            let stream: PartStream = Box::pin(futures::stream::iter([
                Ok(StreamPart::Usage(TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                    provider_cost_usd: provider_cost,
                    ..TokenUsage::default()
                })),
                Ok(StreamPart::Finish(FinishReason::Stop)),
            ]));
            let cfg = CoalesceConfig::new(ProviderKind::OpenRouter, "anthropic/claude-sonnet-4.5")
                .with_pricing(Some(pricing));
            let events: Vec<CoalescedEvent> = coalesce_stream(stream, cfg)
                .map(Result::unwrap)
                .collect()
                .await;
            let Some(CoalescedEvent::Finished(summary)) = events.last() else {
                panic!("expected Finished summary");
            };
            let cost = summary.cost_usd.expect("cost_usd");
            assert!(
                (cost - expected).abs() < 1e-12,
                "provider_cost={provider_cost:?} got={cost} expected={expected}"
            );
        }
    }
}
