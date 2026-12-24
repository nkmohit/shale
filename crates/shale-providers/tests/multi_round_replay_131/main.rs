//! Wire-level regression tests for Issue #131: multi-round tool turns must
//! replay in exact chronological order across OpenAI, Anthropic, and Gemini
//! (including persisted `provider_state` such as thinking blocks and
//! `thoughtSignature`), while remaining 100% backward compatible with legacy
//! single-round SQLite rows.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;

use std::sync::Arc;

use axum::extract::State;

use axum::http::StatusCode;

use axum::response::IntoResponse;

use axum::routing::post;

use axum::{Json, Router};

use futures::StreamExt;

use serde_json::{Value, json};

use shale_core::ids::ConversationId;

use shale_core::mcp::{ToolApprovalState, ToolCallOutput, ToolCallRecord};

use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};

use shale_core::tree::{Message, MessageStatus};

use shale_providers::{
    AnthropicProvider, ChatRequest, GeminiProvider, LlmProvider, OpenAiProvider, StreamPart,
};

use tokio::net::TcpListener;

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

mod replay_chronology;
mod thinking_and_signatures;

fn make_completed_tool_call(
    provider_call_id: &str,
    server_id: &str,
    tool_name: &str,
    arguments: Value,
    output: &str,
    round: Option<(u32, usize, usize)>,
    provider_state: Option<Value>,
) -> ToolCallRecord {
    let mut tc = ToolCallRecord::pending(server_id, tool_name, arguments);
    tc.provider_call_id = Some(provider_call_id.to_owned());
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: output.to_owned(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    if let Some((idx, start, end)) = round {
        tc.round_index = Some(idx);
        tc.round_content_start = Some(start);
        tc.round_content_end = Some(end);
    }
    tc.provider_state = provider_state;
    tc
}

/// Builds a persisted multi-round assistant message matching the layout written
/// by `ChatEngine`:
/// - Round 0: `"Let me read Cargo.toml."` + `read_file`
/// - Round 1: `"Now let me grep."` + `grep`
/// - Final:   `"The answer is 42."`
fn build_multi_round_assistant_msg(
    conv: ConversationId,
    parent_id: shale_core::ids::MessageId,
    provider_kind: ProviderKind,
    model_id: &str,
    state_r0: Option<Value>,
    state_r1: Option<Value>,
) -> Message {
    let r0_text = "Let me read Cargo.toml.";
    let r1_text = "Now let me grep.";
    let final_text = "The answer is 42.";
    let full_content = format!("{r0_text}\n\n{r1_text}\n\n{final_text}");
    let r0_start = 0;
    let r0_end = r0_text.len();
    let r1_start = r0_end + 2;
    let r1_end = r1_start + r1_text.len();

    let mut msg = Message::assistant(
        conv,
        Some(parent_id),
        provider_kind,
        model_id,
        full_content,
        MessageStatus::Complete,
    );
    msg.tool_calls.push(make_completed_tool_call(
        "call_r0",
        "fs",
        "read_file",
        json!({ "path": "Cargo.toml" }),
        "name = \"shale\"",
        Some((0, r0_start, r0_end)),
        state_r0,
    ));
    msg.tool_calls.push(make_completed_tool_call(
        "call_r1",
        "fs",
        "grep",
        json!({ "pattern": "shale" }),
        "src/main.rs:1: shale",
        Some((1, r1_start, r1_end)),
        state_r1,
    ));
    msg
}
