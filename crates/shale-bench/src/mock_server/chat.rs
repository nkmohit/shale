//! The chat endpoint: timed tokens, tool calls and injected faults.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::seed::DeterministicRng;

use super::{MOCK_ARENA_MODELS, MockFaultInjection, ServerState};

#[derive(Debug, Default, Deserialize)]
pub(super) struct MockChatRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<Value>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    max_completion_tokens: Option<usize>,
}

/// Computes deterministic per-token emission offsets relative to TTFT (`t = 0`).
///
/// When `burst_size >= 2`, tokens are grouped into deterministic seeded bursts of
/// `2..=burst_size` chunks spaced `0.5–1.2 ms` apart (matching real LLM decode/framing
/// bursts so an 8 ms coalescer merges multi-token windows even at 80 tok/s), while
/// anchoring inter-burst starts to `idx / tps` (plus bounded jitter) to preserve the
/// exact long-term average token rate.
#[must_use]
pub fn compute_token_emit_offsets(
    token_count: usize,
    tokens_per_sec: f64,
    burst_size: usize,
    jitter_ratio: f64,
    seed: u64,
    model: &str,
) -> Vec<Duration> {
    if token_count == 0 {
        return Vec::new();
    }

    let tps = tokens_per_sec.max(1.0);
    let jitter = jitter_ratio.clamp(0.0, 0.85);
    let mut offsets = Vec::with_capacity(token_count);

    if burst_size <= 1 && jitter <= f64::EPSILON {
        for idx in 0..token_count {
            offsets.push(Duration::from_secs_f64((idx as f64) / tps));
        }
        return offsets;
    }

    let model_hash = model.bytes().fold(seed ^ 0xB057_4E17, |acc, b| {
        acc.wrapping_mul(0x100_0000_01B3).wrapping_add(u64::from(b))
    });
    let mut rng = DeterministicRng::new(model_hash);

    let max_burst = burst_size.max(1);
    let mut idx = 0usize;
    let mut prev_secs = 0.0_f64;

    while idx < token_count {
        let remaining = token_count - idx;
        let burst_len = if max_burst >= 2 && remaining >= 2 {
            let span = (max_burst - 1) as u64;
            let chosen = 2 + (rng.next_u64() % span) as usize;
            chosen.min(remaining)
        } else {
            1
        };

        let burst_start_secs = if idx == 0 {
            0.0
        } else {
            let ideal_secs = (idx as f64) / tps;
            let burst_period = (burst_len as f64) / tps;
            let unit_noise = ((rng.next_u64() % 2_001) as f64 / 1_000.0) - 1.0;
            let jittered = ideal_secs + unit_noise * jitter * burst_period * 0.45;
            jittered.max(prev_secs + 0.000_5)
        };

        offsets.push(Duration::from_secs_f64(burst_start_secs));
        prev_secs = burst_start_secs;

        for _ in 1..burst_len {
            // Sub-millisecond to 1.2 ms intra-burst spacing ensures bursts land inside
            // an 8 ms coalescing frame even on loaded CI runners.
            let intra_ms = 0.45 + ((rng.next_u64() % 750) as f64 / 1_000.0);
            prev_secs += intra_ms / 1_000.0;
            offsets.push(Duration::from_secs_f64(prev_secs));
        }

        idx += burst_len;
    }

    offsets
}

pub(super) async fn handle_chat_completions(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<MockChatRequest>,
) -> Response {
    let req_num = state.requests_served.fetch_add(1, Ordering::Relaxed) + 1;

    match state.config.fault_injection {
        MockFaultInjection::Http429 => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "message": "mock rate limit exceeded",
                        "type": "rate_limit_error",
                        "code": "rate_limit_exceeded"
                    }
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
            return resp;
        }
        MockFaultInjection::Http500 => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": {
                        "message": "mock upstream server error",
                        "type": "server_error",
                        "code": "internal_error"
                    }
                })),
            )
                .into_response();
        }
        MockFaultInjection::None | MockFaultInjection::TruncateAfter { .. } => {}
    }

    let model = req
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| MOCK_ARENA_MODELS[0].0.to_owned());

    let requested_cap = req.max_completion_tokens.or(req.max_tokens);
    let token_count = match requested_cap {
        Some(cap) if cap > 0 => cap.min(state.config.tokens_per_response),
        _ => state.config.tokens_per_response,
    };

    let prompt_tokens = estimate_prompt_tokens(&req.messages);
    let tokens = expected_response_tokens(&model, token_count, state.config.seed);
    let reasoning_chunks = if state.config.emit_reasoning {
        expected_reasoning_chunks(&model)
    } else {
        Vec::new()
    };
    let reasoning_tokens = reasoning_chunks.len() as u64;
    let completion_id = format!("chatcmpl-shale-{req_num:06}");
    let created_unix = 1_768_467_600_u64;
    let is_stream = req.stream.unwrap_or(true);

    if !is_stream {
        if state.config.ttft_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.config.ttft_ms)).await;
        }
        let full_text: String = tokens.concat();
        let out_len = tokens.len() as u64;
        let mut msg_obj = json!({
            "role": "assistant",
            "content": full_text,
        });
        if !reasoning_chunks.is_empty()
            && let Some(obj) = msg_obj.as_object_mut()
        {
            obj.insert(
                "reasoning_content".to_owned(),
                Value::String(reasoning_chunks.concat()),
            );
        }
        return Json(json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created_unix,
            "model": model,
            "choices": [{
                "index": 0,
                "message": msg_obj,
                "finish_reason": if state.config.emit_tool_calls { "tool_calls" } else { "stop" }
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": out_len,
                "total_tokens": prompt_tokens + out_len,
                "prompt_tokens_details": { "cached_tokens": 0 },
                "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
            }
        }))
        .into_response();
    }

    let ttft_ms = state.config.ttft_ms;
    let truncate_after = match state.config.fault_injection {
        MockFaultInjection::TruncateAfter { after_tokens } => Some(after_tokens),
        _ => None,
    };
    let emit_tool_calls = state.config.emit_tool_calls;
    let offsets = compute_token_emit_offsets(
        tokens.len(),
        state.config.tokens_per_sec,
        state.config.burst_size,
        state.config.jitter_ratio,
        state.config.seed,
        &model,
    );

    let sse_stream = futures::stream::unfold(
        SseStreamState::Init {
            completion_id,
            created_unix,
            model,
            tokens,
            offsets,
            reasoning_chunks,
            prompt_tokens,
            reasoning_tokens,
            ttft_ms,
            emit_tool_calls,
            truncate_after,
        },
        |step| async move {
            match step {
                SseStreamState::Init {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    offsets,
                    reasoning_chunks,
                    prompt_tokens,
                    reasoning_tokens,
                    ttft_ms,
                    emit_tool_calls,
                    truncate_after,
                } => {
                    if ttft_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ttft_ms)).await;
                    }
                    let origin = tokio::time::Instant::now();
                    let mut payload = format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": { "role": "assistant", "content": "" },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    }));

                    for r_chunk in &reasoning_chunks {
                        payload.push_str(&format_sse_data(&json!({
                            "id": completion_id,
                            "object": "chat.completion.chunk",
                            "created": created_unix,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": { "reasoning_content": r_chunk },
                                "finish_reason": Value::Null
                            }],
                            "usage": Value::Null
                        })));
                    }

                    if truncate_after == Some(0) {
                        return Some((
                            Ok::<Bytes, Infallible>(Bytes::from(payload)),
                            SseStreamState::Done,
                        ));
                    }

                    let mut next_idx = 0usize;
                    if let Some(first_tok) = tokens.first() {
                        payload.push_str(&format_sse_data(&json!({
                            "id": completion_id,
                            "object": "chat.completion.chunk",
                            "created": created_unix,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": { "content": first_tok },
                                "finish_reason": Value::Null
                            }],
                            "usage": Value::Null
                        })));
                        next_idx = 1;
                    }

                    let next_state = if truncate_after.is_some_and(|cap| next_idx >= cap) {
                        SseStreamState::Done
                    } else if next_idx < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            offsets,
                            prompt_tokens,
                            reasoning_tokens,
                            origin,
                            idx: next_idx,
                            emit_tool_calls,
                            truncate_after,
                        }
                    } else if emit_tool_calls {
                        SseStreamState::ToolCalls {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                            finish_reason: "stop",
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::Streaming {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    offsets,
                    prompt_tokens,
                    reasoning_tokens,
                    origin,
                    idx,
                    emit_tool_calls,
                    truncate_after,
                } => {
                    let offset = offsets.get(idx).copied().unwrap_or(Duration::ZERO);
                    let deadline = origin + offset;
                    tokio::time::sleep_until(deadline).await;

                    let tok = &tokens[idx];
                    let payload = format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": { "content": tok },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    }));

                    let next_idx = idx + 1;
                    let next_state = if truncate_after.is_some_and(|cap| next_idx >= cap) {
                        SseStreamState::Done
                    } else if next_idx < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            offsets,
                            prompt_tokens,
                            reasoning_tokens,
                            origin,
                            idx: next_idx,
                            emit_tool_calls,
                            truncate_after,
                        }
                    } else if emit_tool_calls {
                        SseStreamState::ToolCalls {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                            finish_reason: "stop",
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::ToolCalls {
                    completion_id,
                    created_unix,
                    model,
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens,
                } => {
                    let arg_frag_1 = format!("{{\"model\":\"{model}\",");
                    let arg_frag_2 = "\"stage\":\"arena\"}";
                    let mut payload = String::with_capacity(512);
                    payload.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": format!("call_bench_{completion_id}"),
                                    "type": "function",
                                    "function": {
                                        "name": "bench__inspect",
                                        "arguments": arg_frag_1
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    })));
                    payload.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "function": {
                                        "arguments": arg_frag_2
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    })));

                    Some((
                        Ok::<Bytes, Infallible>(Bytes::from(payload)),
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens,
                            reasoning_tokens,
                            finish_reason: "tool_calls",
                        },
                    ))
                }
                SseStreamState::Trailer {
                    completion_id,
                    created_unix,
                    model,
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    finish_reason,
                } => {
                    let mut trailer = String::with_capacity(512);
                    trailer.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": finish_reason
                        }],
                        "usage": Value::Null
                    })));
                    trailer.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [],
                        "usage": {
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens,
                            "prompt_tokens_details": { "cached_tokens": 0 },
                            "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
                        }
                    })));
                    trailer.push_str("data: [DONE]\n\n");

                    Some((
                        Ok::<Bytes, Infallible>(Bytes::from(trailer)),
                        SseStreamState::Done,
                    ))
                }
                SseStreamState::Done => None,
            }
        },
    );

    let mut response = Response::new(Body::from_stream(sse_stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

enum SseStreamState {
    Init {
        completion_id: String,
        created_unix: u64,
        model: String,
        tokens: Vec<String>,
        offsets: Vec<Duration>,
        reasoning_chunks: Vec<String>,
        prompt_tokens: u64,
        reasoning_tokens: u64,
        ttft_ms: u64,
        emit_tool_calls: bool,
        truncate_after: Option<usize>,
    },
    Streaming {
        completion_id: String,
        created_unix: u64,
        model: String,
        tokens: Vec<String>,
        offsets: Vec<Duration>,
        prompt_tokens: u64,
        reasoning_tokens: u64,
        origin: tokio::time::Instant,
        idx: usize,
        emit_tool_calls: bool,
        truncate_after: Option<usize>,
    },
    ToolCalls {
        completion_id: String,
        created_unix: u64,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: u64,
    },
    Trailer {
        completion_id: String,
        created_unix: u64,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: u64,
        finish_reason: &'static str,
    },
    Done,
}

fn format_sse_data(value: &Value) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    format!("data: {encoded}\n\n")
}

fn estimate_prompt_tokens(messages: &[Value]) -> u64 {
    let total_chars: usize = messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(str::len)
        .sum();
    ((total_chars / 4).max(16)) as u64
}

fn expected_reasoning_chunks(model: &str) -> Vec<String> {
    vec![
        format!("Evaluating Arena stream pacing for `{model}`: "),
        "checking 8 ms frame coalescer batching ".to_owned(),
        "and incremental Markdown block freezing ".to_owned(),
        "before emitting final structured summary.".to_owned(),
    ]
}

/// Deterministically generates `token_count` realistic Markdown + Rust code + benchmark table
/// token chunks for `model`.
///
/// Exposed publicly so benchmark runners and tests can verify 0 dropped tokens and
/// character-for-character equality across concurrent Arena streams.
#[must_use]
pub fn expected_response_tokens(model: &str, token_count: usize, seed: u64) -> Vec<String> {
    let count = token_count.max(1);
    let model_hash = model.bytes().fold(seed, |acc, b| {
        acc.wrapping_mul(0x100_0000_01B3).wrapping_add(u64::from(b))
    });
    let variant = (model_hash % 4) + 1;

    let template_tokens: &[&str] = &[
        "### ",
        "Arena ",
        "Column ",
        "Analysis ",
        "— ",
        "`",
        model,
        "`\n\n",
        "Coalescing ",
        "incoming ",
        "SSE ",
        "deltas ",
        "into ",
        "**8 ms** ",
        "frame ",
        "windows ",
        "keeps ",
        "120 Hz ",
        "GPU ",
        "layout ",
        "below ",
        "`320 µs` ",
        "even ",
        "at ",
        "4×80 ",
        "tok/s ",
        "✓.\n\n",
        "```rust\n",
        "pub ",
        "struct ",
        "FrameAccumulator ",
        "{\n",
        "    buffer: ",
        "String,\n",
        "    flushes: ",
        "u64,\n",
        "    window_us: ",
        "u64,\n",
        "}\n\n",
        "impl ",
        "FrameAccumulator ",
        "{\n",
        "    pub ",
        "fn ",
        "push_delta(&mut ",
        "self, ",
        "chunk: ",
        "&str) ",
        "{\n",
        "        self.buffer.push_str(chunk);\n",
        "    }\n",
        "}\n",
        "```\n\n",
        "| Metric ",
        "| Target ",
        "| Observed ",
        "| Status |\n",
        "| --- ",
        "| ---: ",
        "| ---: ",
        "| :---: |\n",
        "| Branch switch ",
        "| < 1.0 ms ",
        "| 0.04 ms ",
        "| PASS |\n",
        "| FTS5 100k ",
        "| < 50.0 ms ",
        "| 4.8 ms ",
        "| PASS |\n",
        "| Arena flush ",
        "| < 2.0 ms ",
        "| 0.03 ms ",
        "| PASS |\n\n",
    ];

    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        if idx < template_tokens.len() {
            out.push(template_tokens[idx].to_owned());
        } else {
            let cycle = idx - template_tokens.len();
            let token_str = match cycle % 8 {
                0 => format!("Step {cycle} (v{variant}): "),
                1 => "verified ".to_owned(),
                2 => "zero-copy ".to_owned(),
                3 => "UTF-8 ".to_owned(),
                4 => "framing ".to_owned(),
                5 => "with ".to_owned(),
                6 => "`0` dropped ".to_owned(),
                _ => "chunks.\n".to_owned(),
            };
            out.push(token_str);
        }
    }
    out
}
