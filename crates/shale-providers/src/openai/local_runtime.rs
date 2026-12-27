//! Native APIs of Ollama and LM Studio, for what `/v1` cannot do.
//!
//! Ollama's OpenAI-compatible endpoint has no way to set the context size, so chats
//! use `POST /api/chat`. Context sizes are read from `/api/show`, `/api/ps` and LM
//! Studio's `/api/v0/models`. None of these loads a model.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use shale_core::local_runtime::{
    KeepLoaded, LoadedModel, ModelHost, ServedContext, same_ollama_model,
};
use shale_core::outside_text::clean_outside_text;
use shale_core::provider::ProviderKind;
use shale_core::tokens::{MESSAGE_OVERHEAD_TOKENS, estimate_tokens};
use shale_core::tree::{Message, Role};
use tokio_util::sync::CancellationToken;

use super::OpenAiProvider;
use crate::convert::{
    ToolImages, args_object, assistant_replay_rounds, attachment_text, call_id, has_origin,
    inline_image, may_be_tool_image_rejection, next_synthetic_call_id, object_schema, system_text,
    tool_image_label, tool_message_as_user, tool_message_is_empty, tool_replay_state, tool_result,
};
use crate::error::{ProviderError, redact};
use crate::http::{
    Flow, ReqCtx, RetryRule, SseDecoder, StreamRequest, drive_sse, get_json, join_url, send_request,
};
use crate::sse::MAX_EVENT_BYTES;
use crate::sse::SseEvent;
use crate::traits::{ChatRequest, PartStream, StreamPart};

use super::models::positive_u32_field;
use super::stream::{OpenAiSseDecoder, should_split_inline_think};

/// Longest wait for all context lookups of one model list.
const CONTEXT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// `/api/show` requests in flight at once.
const CONTEXT_LOOKUP_CONCURRENCY: usize = 8;
/// First Ollama version whose `/api/chat` knows `truncate`.
const REFUSES_LONG_PROMPTS_SINCE: (u32, u32, u32) = (0, 12, 6);

impl OpenAiProvider {
    /// Streams a chat through Ollama's `POST /api/chat`.
    pub(super) async fn stream_ollama_chat(
        &self,
        req: &ChatRequest,
        cancel: &CancellationToken,
        attempts: &mut u32,
        tool_images: &mut ToolImages,
    ) -> Result<PartStream, ProviderError> {
        let url = join_url(&self.ollama_root(), "api/chat");
        let headers = self.build_headers(false)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        let host = ModelHost::of(self.kind, &self.base_url.url, &req.model);
        let mut body = ollama_chat_body(req, host, &self.reasoning_origin, tool_images)?;
        let resp = loop {
            let sent = send_request(
                || {
                    self.stream_client
                        .post(&url)
                        .headers(headers.clone())
                        .json(&body)
                },
                &ctx,
                cancel,
                attempts,
                Some(req.response_header_timeout),
            )
            .await;
            match sent {
                Ok(resp) => break resp,
                // Before the arm for `think`, because a model name can contain that word.
                Err(ProviderError::Http {
                    status: 400,
                    ref message,
                }) if body.get("tools").is_some()
                    && super::refuses_tools(&message.to_ascii_lowercase()) =>
                {
                    req.mark_tools_rejected();
                    if let Some(fields) = body.as_object_mut() {
                        fields.remove("tools");
                    }
                }
                Err(ProviderError::Http {
                    status,
                    ref message,
                }) if !tool_images.is_empty() && may_be_tool_image_rejection(status, message) => {
                    tracing::debug!(status, "retrying Ollama request without tool images");
                    req.tool_image_report.set_refused();
                    *tool_images = ToolImages::default();
                    let messages = ollama_messages(req, &self.reasoning_origin, tool_images)?;
                    if let Some(fields) = body.as_object_mut() {
                        fields.insert("messages".into(), Value::Array(messages));
                    }
                }
                // `"x" does not support thinking`, or an unknown level. `/v1` ignores
                // the setting for such models, so a saved effort must not fail here.
                Err(ProviderError::Http {
                    status: 400 | 422,
                    ref message,
                }) if body.get("think").is_some()
                    && message.to_ascii_lowercase().contains("think") =>
                {
                    if let Some(fields) = body.as_object_mut() {
                        fields.remove("think");
                    }
                }
                Err(ProviderError::ContextLength { ref message })
                | Err(ProviderError::Http { ref message, .. })
                    if is_prompt_too_long(message) =>
                {
                    return Err(self.prompt_too_long(req, host).await);
                }
                Err(err) => return Err(err),
            }
        };
        let request = StreamRequest {
            client: self.stream_client.clone(),
            url,
            headers,
            body,
            label: self.label(),
            secret: self.api_key.clone(),
            attempts: *attempts,
            retry: RetryRule::Transient,
            max_event_bytes: MAX_EVENT_BYTES,
            header_timeout: req.response_header_timeout,
        };
        let (label, secret) = (self.label(), self.api_key.clone());
        let split_think = should_split_inline_think(self.kind, &req.model);
        let offers_tools = !req.tools.is_empty();
        Ok(drive_sse(
            resp,
            request,
            move || {
                OllamaDecoder::new(OpenAiSseDecoder::new(
                    label,
                    secret.clone(),
                    split_think,
                    offers_tools,
                ))
            },
            cancel.clone(),
            self.idle_timeout,
        ))
    }

    /// Explains a refused prompt with the size in use and what the user can change.
    async fn prompt_too_long(&self, req: &ChatRequest, host: ModelHost) -> ProviderError {
        // The model is loaded at this point, so the server knows its size.
        let in_use = tokio::time::timeout(CONTEXT_LOOKUP_TIMEOUT, self.ollama_loaded_models())
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|loaded| {
                loaded
                    .into_iter()
                    .find(|model| same_ollama_model(&model.name, &req.model))?
                    .context_length
            })
            .or(req.num_ctx);
        let size = in_use.map_or_else(String::new, |size| format!(" of {size} tokens"));
        let advice = if host == ModelHost::Ollama {
            "Raise Context size on the Ollama card in Settings → Providers (it uses more memory), or send less text."
        } else {
            "Send less text, or choose a model with a larger context."
        };
        ProviderError::ContextLength {
            message: format!(
                "{}: this chat does not fit in the context{size} that {} runs with, so it was not answered. {advice}",
                self.label(),
                req.model
            ),
        }
    }

    /// Whether chats go to `/api/chat` on a server that knows `truncate: false`. Older
    /// versions ignore the field and still drop the oldest messages without an error.
    pub(super) async fn ollama_refuses_long_prompts(&self) -> bool {
        if self.native_chat_refused.load(Ordering::Relaxed) {
            return false;
        }
        let url = join_url(&self.ollama_root(), "api/version");
        tokio::time::timeout(CONTEXT_LOOKUP_TIMEOUT, self.local_json(&url, None))
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|json| parse_version(json.get("version")?.as_str()?))
            .is_some_and(|version| version >= REFUSES_LONG_PROMPTS_SINCE)
    }

    /// Reads the context sizes of `models` without loading any of them.
    ///
    /// Models that the server does not answer for in time are left out.
    pub(super) async fn local_model_contexts(
        &self,
        models: &[String],
    ) -> HashMap<String, ServedContext> {
        let lookup = async {
            match self.kind {
                ProviderKind::Ollama => self.ollama_contexts(models).await,
                ProviderKind::LmStudio => {
                    let url = join_url(&self.ollama_root(), "api/v0/models");
                    self.local_json(&url, None)
                        .await
                        .map(|json| parse_lm_studio_contexts(&json))
                        .unwrap_or_default()
                }
                _ => HashMap::new(),
            }
        };
        tokio::time::timeout(CONTEXT_LOOKUP_TIMEOUT * 2, lookup)
            .await
            .unwrap_or_default()
    }

    async fn ollama_contexts(&self, models: &[String]) -> HashMap<String, ServedContext> {
        let deadline = tokio::time::Instant::now() + CONTEXT_LOOKUP_TIMEOUT;
        let show_url = join_url(&self.ollama_root(), "api/show");
        let loaded = tokio::time::timeout_at(deadline, self.ollama_loaded_models())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let mut shown = futures::stream::iter(models.to_vec())
            .map(|model: String| {
                let show_url = &show_url;
                async move {
                    let body = json!({ "model": model });
                    let answer = self.local_json(show_url, Some(&body)).await;
                    (model, answer.map(|json| parse_ollama_show(&json)))
                }
            })
            .buffer_unordered(CONTEXT_LOOKUP_CONCURRENCY);
        let mut contexts = HashMap::new();
        // Keep the answers that arrived when the time runs out.
        while let Ok(Some((model, answer))) = tokio::time::timeout_at(deadline, shown.next()).await
        {
            if let Ok(context) = answer {
                contexts.insert(model, context);
            }
        }
        for model in models {
            if let Some(size) = loaded
                .iter()
                .find(|copy| same_ollama_model(&copy.name, model))
                .and_then(|copy| copy.context_length)
            {
                let context = contexts.entry(model.clone()).or_default();
                // A size from the configuration outlives the loaded copy.
                context.server_size.get_or_insert(size);
            }
        }
        contexts
    }

    /// The models that Ollama holds in memory, from `/api/ps`.
    pub(super) async fn ollama_loaded_models(&self) -> Result<Vec<LoadedModel>, ProviderError> {
        let url = join_url(&self.ollama_root(), "api/ps");
        let json = self.local_json(&url, None).await?;
        let bytes = |item: &Value, field| item.get(field).and_then(Value::as_u64).unwrap_or(0);
        Ok(json
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let name = item.get("model").or_else(|| item.get("name"))?.as_str()?;
                Some(LoadedModel {
                    name: name.to_owned(),
                    context_length: positive_u32_field(item, &["context_length"]),
                    size: bytes(item, "size"),
                    size_vram: bytes(item, "size_vram"),
                })
            })
            .collect())
    }

    /// Frees the memory of `model`, or of every loaded model, and returns the names.
    ///
    /// `/api/ps` is read first, because some Ollama versions would load a model that is
    /// not in memory just to unload it again.
    pub(super) async fn unload_ollama_models(
        &self,
        model: Option<&str>,
    ) -> Result<Vec<String>, ProviderError> {
        let url = join_url(&self.ollama_root(), "api/generate");
        let mut unloaded = Vec::new();
        for LoadedModel { name, .. } in self.ollama_loaded_models().await? {
            if model.is_some_and(|wanted| !same_ollama_model(&name, wanted)) {
                continue;
            }
            let body = json!({ "model": name, "keep_alive": 0, "stream": false });
            self.local_json(&url, Some(&body)).await?;
            unloaded.push(name);
        }
        Ok(unloaded)
    }

    /// Sends a GET, or a POST when there is a `body`, and parses the JSON answer.
    async fn local_json(&self, url: &str, body: Option<&Value>) -> Result<Value, ProviderError> {
        let headers = self.build_headers(false)?;
        let ctx = ReqCtx {
            label: self.label(),
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        get_json(
            || match body {
                Some(body) => self
                    .meta_client
                    .post(url)
                    .headers(headers.clone())
                    .json(body),
                None => self.meta_client.get(url).headers(headers.clone()),
            },
            &ctx,
        )
        .await
    }
}

/// Ollama has three wordings for a prompt that it did not shorten, depending on its
/// version and on the engine that runs the model.
fn is_prompt_too_long(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "exceeds the context length",
        "longer than the context length",
        "exceeds the available context",
    ]
    .iter()
    .any(|wording| message.contains(wording))
}

/// Parses `0.12.6` and `0.12.6-rc1`. Unnumbered development builds report `0.0.0`.
fn parse_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut numbers = version
        .trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(str::parse);
    let mut next = || numbers.next()?.ok();
    Some((next()?, next()?, next()?))
}

fn parse_ollama_show(json: &Value) -> ServedContext {
    let model_max = json.get("model_info").and_then(|info| {
        let architecture = info.get("general.architecture")?.as_str()?;
        positive_u32_field(info, &[&format!("{architecture}.context_length")])
    });
    // Newer servers report the size that OLLAMA_CONTEXT_LENGTH or the model sets.
    // Older ones only list the parameters of the model, one `name value` per line.
    let server_size = positive_u32_field(json, &["serving_context_length"]).or_else(|| {
        json.get("parameters")?.as_str()?.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("num_ctx"))
                .then(|| words.next()?.parse().ok())
                .flatten()
                .filter(|&size| size > 0)
        })
    });
    ServedContext {
        model_max,
        server_size,
    }
}

fn parse_lm_studio_contexts(json: &Value) -> HashMap<String, ServedContext> {
    json.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.trim();
            Some((
                id.to_owned(),
                ServedContext {
                    model_max: positive_u32_field(item, &["max_context_length"]),
                    server_size: positive_u32_field(item, &["loaded_context_length"]),
                },
            ))
        })
        .collect()
}

fn ollama_chat_body(
    req: &ChatRequest,
    host: ModelHost,
    origin: &str,
    tool_images: &ToolImages,
) -> Result<Value, ProviderError> {
    let mut body = Map::new();
    body.insert("model".into(), Value::String(req.model.clone()));
    body.insert("stream".into(), Value::Bool(true));
    body.insert(
        "messages".into(),
        Value::Array(ollama_messages(req, origin, tool_images)?),
    );
    // Without this, Ollama drops the oldest messages of a chat that does not fit and says
    // nothing. Versions before 0.12.6 ignore the field, see `ollama_refuses_long_prompts`.
    body.insert("truncate".into(), Value::Bool(false));

    let mut options = Map::new();
    if let Some(temperature) = req.params.temperature {
        options.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = req.params.top_p {
        options.insert("top_p".into(), json!(top_p));
    }
    if let Some(max_tokens) = req.params.max_tokens {
        options.insert("num_predict".into(), json!(max_tokens.max(1)));
    }
    if host == ModelHost::Ollama {
        if let Some(num_ctx) = req.num_ctx {
            options.insert("num_ctx".into(), json!(num_ctx));
        }
        // `UnloadAfterReply` is a separate request once the whole turn is over. Sent
        // here, it would reload the model for every round of a tool loop.
        match req.keep_loaded {
            KeepLoaded::ServerDefault | KeepLoaded::UnloadAfterReply => {}
            KeepLoaded::Minutes(minutes) => {
                body.insert("keep_alive".into(), json!(format!("{minutes}m")));
            }
            KeepLoaded::Forever => {
                body.insert("keep_alive".into(), json!(-1));
            }
        }
    }
    body.insert("options".into(), Value::Object(options));

    if let Some(effort) = req.params.reasoning_effort {
        body.insert("think".into(), Value::String(effort.to_string()));
    } else if req.minimize_reasoning {
        // gpt-oss always reasons and only knows levels.
        let always_reasons = req.model.to_ascii_lowercase().contains("gpt-oss");
        let think = if always_reasons {
            json!("low")
        } else {
            json!(false)
        };
        body.insert("think".into(), think);
    }
    if !req.tools.is_empty() {
        let tools = req
            .wire_tools()
            .map(|(wire_name, spec)| {
                json!({
                    "type": "function",
                    "function": {
                        "name": wire_name,
                        "description": clean_outside_text(&spec.description),
                        "parameters": object_schema(&spec.input_schema),
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

/// The native format differs from `/v1` in three ways: images are a list of plain
/// base64 strings, tool arguments are an object, and tool results name their tool.
///
/// Images of tools follow the results of their round in one user message.
fn ollama_messages(
    req: &ChatRequest,
    origin: &str,
    tool_images: &ToolImages,
) -> Result<Vec<Value>, ProviderError> {
    let mut out = Vec::new();
    if let Some(system) = system_text(&req.params, &req.messages) {
        out.push(json!({ "role": "system", "content": system }));
    }
    for msg in &req.messages {
        match msg.role {
            Role::System => {}
            Role::Tool if tool_message_is_empty(msg) => {}
            Role::Tool => out.push(ollama_user_message(&tool_message_as_user(msg))?),
            Role::User => out.push(ollama_user_message(msg)?),
            Role::Assistant => {
                for round in assistant_replay_rounds(msg) {
                    if round.tool_calls.is_empty() && round.text.trim().is_empty() {
                        continue;
                    }
                    let mut wire = json!({ "role": "assistant", "content": round.text });
                    if has_origin(msg, origin)
                        && msg.model_id.as_deref() == Some(req.model.as_str())
                        && let Some(thinking) = round.tool_calls.iter().find_map(|call| {
                            tool_replay_state(
                                &req.replay_state,
                                msg,
                                call,
                                ProviderKind::Ollama,
                                &req.model,
                            )?
                            .get("reasoning")?
                            .as_str()
                        })
                    {
                        wire["thinking"] = json!(thinking);
                    }
                    let mut results = Vec::new();
                    let mut calls = Vec::new();
                    let mut image_labels = Vec::new();
                    let mut images = Vec::new();
                    for call in round.tool_calls {
                        let name = req.tool_names.wire_name(&call.server_id, &call.tool_name);
                        calls.push(json!({
                            "id": call_id(call),
                            "function": {
                                "name": name,
                                "arguments": args_object(&call.arguments),
                            }
                        }));
                        let result = tool_images.result(call);
                        if !result.images.is_empty() {
                            image_labels.push(tool_image_label(&name, result.images.len()));
                            images.extend(
                                result.images.iter().map(|image| json!(&*image.data_base64)),
                            );
                        }
                        results.push(json!({
                            "role": "tool",
                            "tool_name": name,
                            "tool_call_id": call_id(call),
                            "content": result.text,
                        }));
                    }
                    if !calls.is_empty() {
                        wire["tool_calls"] = Value::Array(calls);
                    }
                    out.push(wire);
                    out.append(&mut results);
                    if !images.is_empty() {
                        out.push(json!({
                            "role": "user",
                            "content": image_labels.join("\n"),
                            "images": images,
                        }));
                    }
                }
            }
        }
    }
    Ok(out)
}

fn ollama_user_message(msg: &Message) -> Result<Value, ProviderError> {
    let mut wire = json!({ "role": "user", "content": user_text(msg) });
    let mut images = Vec::new();
    for attachment in &msg.attachments {
        if let Some(image) = inline_image(attachment, ProviderKind::Ollama)? {
            images.push(Value::String(image.data_base64.to_owned()));
        }
    }
    if !images.is_empty() {
        wire["images"] = Value::Array(images);
    }
    Ok(wire)
}

/// Message text followed by its text attachments.
fn user_text(msg: &Message) -> String {
    let mut text = msg.content.clone();
    for inlined in msg.attachments.iter().filter_map(attachment_text) {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&inlined);
    }
    text
}

/// Estimates the tokens of the text that `req` sends.
///
/// Images and tool definitions are left out, because their cost depends on the model.
/// The result is therefore a low estimate, which suits a check for lost input.
#[must_use]
pub fn estimate_prompt_tokens(req: &ChatRequest) -> u64 {
    let mut total = system_text(&req.params, &req.messages).map_or(0, |system| {
        estimate_tokens(&system) + MESSAGE_OVERHEAD_TOKENS
    });
    for msg in &req.messages {
        match msg.role {
            Role::System => {}
            Role::Tool if tool_message_is_empty(msg) => {}
            Role::Tool => {
                let text = tool_message_as_user(msg).content;
                total += estimate_tokens(&text) + MESSAGE_OVERHEAD_TOKENS;
            }
            Role::User => total += estimate_tokens(&user_text(msg)) + MESSAGE_OVERHEAD_TOKENS,
            Role::Assistant => {
                for round in assistant_replay_rounds(msg) {
                    total += estimate_tokens(round.text) + MESSAGE_OVERHEAD_TOKENS;
                    for call in round.tool_calls {
                        total += estimate_tokens(&call.arguments.to_string());
                        total += estimate_tokens(&tool_result(call).0);
                    }
                }
            }
        }
    }
    total as u64
}

#[derive(Debug, Deserialize)]
struct OllamaChunk {
    #[serde(default)]
    message: Option<OllamaMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    prompt_eval_cached_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    status: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct OllamaMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OllamaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OllamaToolCall {
    #[serde(default)]
    id: Option<String>,
    function: OllamaFunction,
}

#[derive(Debug, Deserialize)]
struct OllamaFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}

impl OllamaChunk {
    /// The same content as a `/v1` chunk, so that both formats share one decoder.
    fn into_openai(self) -> Value {
        let mut chunk = Map::new();
        if let Some(message) = self.error {
            chunk.insert(
                "error".into(),
                json!({ "message": message, "code": self.status }),
            );
        }
        let mut choice = Map::new();
        if let Some(message) = self.message {
            let calls: Vec<Value> = message
                .tool_calls
                .into_iter()
                .flatten()
                .map(|call| {
                    // Calls arrive whole. Without an ID, which older servers leave out,
                    // two calls would be joined into one.
                    let id = call
                        .id
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(next_synthetic_call_id);
                    let arguments = args_object(&call.function.arguments).to_string();
                    json!({
                        "id": id,
                        "function": { "name": call.function.name, "arguments": arguments },
                    })
                })
                .collect();
            choice.insert(
                "delta".into(),
                json!({
                    "content": message.content,
                    "reasoning": message.thinking,
                    "tool_calls": calls,
                }),
            );
        }
        if self.done {
            let reason = self.done_reason.unwrap_or_else(|| "stop".to_owned());
            choice.insert("finish_reason".into(), Value::String(reason));
            chunk.insert(
                "usage".into(),
                json!({
                    "prompt_tokens": self.prompt_eval_count,
                    "completion_tokens": self.eval_count,
                    "prompt_tokens_details": { "cached_tokens": self.prompt_eval_cached_count },
                }),
            );
        }
        chunk.insert("choices".into(), json!([choice]));
        Value::Object(chunk)
    }
}

struct OllamaDecoder {
    inner: OpenAiSseDecoder,
    at_line_start: bool,
}

impl OllamaDecoder {
    const fn new(inner: OpenAiSseDecoder) -> Self {
        Self {
            inner,
            at_line_start: true,
        }
    }
}

impl SseDecoder for OllamaDecoder {
    /// Frames newline-delimited JSON as SSE, so that it gets the same size limits, idle
    /// timeout and cancellation as every other stream. JSON never contains a raw newline.
    fn frame(&mut self, chunk: Bytes) -> Bytes {
        let mut framed = BytesMut::with_capacity(chunk.len() + 16);
        for part in chunk.split_inclusive(|&byte| byte == b'\n') {
            if self.at_line_start {
                framed.extend_from_slice(b"data: ");
            }
            framed.extend_from_slice(part);
            self.at_line_start = part.ends_with(b"\n");
            if self.at_line_start {
                framed.extend_from_slice(b"\n");
            }
        }
        framed.freeze()
    }

    fn saw_output(&self) -> bool {
        self.inner.saw_output()
    }

    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Flow::Continue);
        }
        let chunk: OllamaChunk = serde_json::from_str(data).map_err(|e| {
            ProviderError::Protocol(format!(
                "{}: malformed JSON chunk ({})",
                self.inner.label,
                redact(&e.to_string(), self.inner.secret.as_ref())
            ))
        })?;
        let done = chunk.done;
        let translated = SseEvent {
            data: chunk.into_openai().to_string(),
            ..event
        };
        self.inner.on_event(translated, out)?;
        if done {
            self.inner.finalize(out);
            return Ok(Flow::Done);
        }
        Ok(Flow::Continue)
    }

    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError> {
        self.inner.on_eof(out)
    }

    fn on_abort(&mut self, out: &mut VecDeque<StreamPart>) {
        self.inner.on_abort(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoder() -> OllamaDecoder {
        OllamaDecoder::new(OpenAiSseDecoder::new("Ollama", None, false, false))
    }

    #[test]
    fn json_lines_split_anywhere_become_whole_events() {
        let raw = "{\"a\":\"é\"}\n{\"b\":2}\r\n{\"c\":3}";
        for size in 1..raw.len() {
            let mut decoder = decoder();
            let mut parser = crate::sse::SseParser::new();
            let mut events = Vec::new();
            for chunk in raw.as_bytes().chunks(size) {
                let framed = decoder.frame(Bytes::copy_from_slice(chunk));
                events.extend(parser.push(&framed).expect("parse"));
            }
            events.extend(parser.finish().expect("finish"));
            let data: Vec<_> = events.into_iter().map(|event| event.data).collect();
            assert_eq!(data, ["{\"a\":\"é\"}", "{\"b\":2}", "{\"c\":3}"]);
        }
    }

    #[test]
    fn imported_tool_rows_reach_ollama() {
        let history = crate::convert::tool_row_fixtures::imported_history();
        let req = ChatRequest::new("llama3.2", history, Default::default());
        let messages = ollama_messages(&req, "", &ToolImages::default()).expect("messages");
        let text = messages[1]["content"].as_str().expect("tool text");
        crate::convert::tool_row_fixtures::assert_framed(text);
    }

    #[test]
    fn tool_images_follow_the_results_of_their_round() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend([0, 0, 0, 4, 0, 0, 0, 3, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
        let image =
            shale_core::ToolImage::from_base64(&shale_core::encode_base64(&png)).expect("png");
        let mut call = shale_core::ToolCallRecord::pending("browser", "shot", json!({}));
        call.output = Some(shale_core::ToolCallOutput {
            content: "done".into(),
            is_error: false,
            structured_content: None,
            parts: vec![shale_core::ToolOutputPart::Image(image.clone())],
        });
        let mut reply = Message::assistant(
            shale_core::ConversationId::new(),
            None,
            ProviderKind::Ollama,
            "llava",
            "",
            shale_core::MessageStatus::Complete,
        );
        reply.tool_calls.push(call);
        let req = ChatRequest::new("llava", vec![reply], Default::default()).with_vision(true);
        let rules = super::super::tool_image_rules(ProviderKind::Ollama, "http://localhost:11434");

        let messages = ollama_messages(&req, "", &ToolImages::select(&req, rules)).expect("body");
        let roles: Vec<&str> = messages.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, ["assistant", "tool", "user"]);
        assert_eq!(messages[2]["images"], json!([&*image.data_base64]));

        let messages = ollama_messages(&req, "", &ToolImages::default()).expect("body");
        assert_eq!(messages.len(), 2);
        let text = messages[1]["content"].as_str().expect("text");
        assert!(text.contains("1 of 1 images"), "{text}");
    }

    #[test]
    fn background_requests_turn_thinking_off() {
        for (model, think) in [("qwen3:8b", json!(false)), ("gpt-oss:20b", json!("low"))] {
            let req = ChatRequest::new(model, Vec::new(), Default::default())
                .with_minimized_reasoning(true);
            let body = ollama_chat_body(&req, ModelHost::Ollama, "", &ToolImages::default())
                .expect("body");
            assert_eq!(body["think"], think, "{model}");
        }
    }

    #[test]
    fn configured_size_comes_from_the_server_field_or_the_model_parameters() {
        let mut show = json!({
            "parameters": "stop    \"<|eot|>\"\nnum_ctx                        16384",
            "model_info": { "general.architecture": "llama", "llama.context_length": 131_072 },
        });
        let expected = |server_size| ServedContext {
            model_max: Some(131_072),
            server_size: Some(server_size),
        };
        assert_eq!(parse_ollama_show(&show), expected(16_384));
        show["serving_context_length"] = json!(32_768);
        assert_eq!(parse_ollama_show(&show), expected(32_768));
    }

    #[test]
    fn versions_are_compared_by_number() {
        for (version, refuses) in [
            ("0.12.5", false),
            ("0.12.6", true),
            ("0.12.6-rc1", true),
            ("v0.40.25", true),
            ("0.9.10", false),
            ("0.0.0", false),
        ] {
            let parsed = parse_version(version).expect(version);
            assert_eq!(parsed >= REFUSES_LONG_PROMPTS_SINCE, refuses, "{version}");
        }
        assert_eq!(parse_version("main"), None);
    }

    #[test]
    fn tool_descriptions_are_sanitized_in_local_runtime_request_body() {
        let conv_id = shale_core::ConversationId::new();
        let msg = Message::user(conv_id, None, "List files");
        let spec = shale_core::McpToolSpec {
            server_id: "fs".into(),
            name: "list_dir".into(),
            description:
                "\u{FEFF}List\u{200B} \u{202E}files\u{2066} \x1b[31min\x1b[0m \u{E0041}folder"
                    .into(),
            input_schema: json!({"type": "object", "properties": {}}),
            title: Some("\u{200B}\u{202E}\x1b[31mList\x1b[0m".into()),
            ..shale_core::McpToolSpec::default()
        };
        let req =
            ChatRequest::new("llama3.2", vec![msg], Default::default()).with_tools(vec![spec]);

        let body = ollama_chat_body(&req, ModelHost::Ollama, "", &ToolImages::default())
            .expect("build local runtime request body");
        let desc = body["tools"][0]["function"]["description"]
            .as_str()
            .expect("tool description");
        assert_eq!(desc, "List files in folder");
    }
}
