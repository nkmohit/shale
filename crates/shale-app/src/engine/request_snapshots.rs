//! Capturing, sanitizing, persisting, and loading per-message provider request snapshots.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;
use shale_core::{
    ConversationId, CoreEvent, MessageId, MessageRequestSnapshot, ProviderKind,
    RequestAttachmentSnapshot, RequestMessageSnapshot, RequestRoundSnapshot,
    RequestToolCallSnapshot, RequestToolSnapshot, Role, WindowId,
};
use shale_providers::ChatRequest;
use tokio::sync::Mutex as AsyncMutex;

use super::EngineState;

/// Combines `params.system_prompt` and any non-blank `Role::System` messages,
/// matching `shale_providers`' wire-level system prompt composition.
fn combined_system_prompt(chat_req: &ChatRequest) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(sp) = chat_req.params.system_prompt.as_deref()
        && !sp.trim().is_empty()
    {
        parts.push(sp);
    }
    for msg in &chat_req.messages {
        if msg.role == Role::System && !msg.content.trim().is_empty() {
            parts.push(&msg.content);
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Builds a sanitized, bounded round snapshot from the finalized [`ChatRequest`] right before
/// it is sent to the provider (after folder setup, RAG injection, image fitting, and tool scoping).
pub(super) fn capture_round_snapshot(
    chat_req: &ChatRequest,
    round_index: u32,
) -> RequestRoundSnapshot {
    let messages = chat_req
        .messages
        .iter()
        .map(|msg| RequestMessageSnapshot {
            role: msg.role,
            content: msg.content.clone(),
            reasoning: msg.reasoning.clone(),
            attachments: msg
                .attachments
                .iter()
                .map(|att| RequestAttachmentSnapshot {
                    name: att.name.clone(),
                    mime_type: att.mime_type.clone(),
                    kind: att.kind,
                    size_bytes: att.size_bytes,
                    data_included: att.has_image_data(),
                })
                .collect(),
            tool_calls: msg
                .tool_calls
                .iter()
                .map(|tc| RequestToolCallSnapshot {
                    server_id: tc.server_id.clone(),
                    tool_name: tc.tool_name.clone(),
                    arguments: tc.arguments.clone(),
                    output: tc.output.as_ref().map(|o| o.content.clone()),
                    is_error: tc.output.as_ref().is_some_and(|o| o.is_error),
                    image_count: tc.output.as_ref().map_or(0, |o| o.images().count()),
                    truncated: false,
                })
                .collect(),
            truncated: false,
        })
        .collect();

    let tools = chat_req
        .wire_tools()
        .map(|(wire_name, spec)| RequestToolSnapshot {
            wire_name,
            server_id: spec.server_id.clone(),
            name: spec.name.clone(),
            description: spec.description.clone(),
            input_schema: spec.input_schema.clone(),
            truncated: false,
        })
        .collect();

    RequestRoundSnapshot {
        round_index,
        messages,
        omitted_messages: 0,
        tools,
        omitted_tools: 0,
        replay_state_entries: u32::try_from(chat_req.replay_state.len()).unwrap_or(u32::MAX),
        truncated: false,
    }
}

/// Constructs a sanitized, bounded [`MessageRequestSnapshot`] from round 0's finalized request.
pub(super) fn build_request_snapshot(
    provider: ProviderKind,
    chat_req: &ChatRequest,
    round_index: u32,
) -> MessageRequestSnapshot {
    let mut snapshot = MessageRequestSnapshot {
        provider,
        model: chat_req.model.clone(),
        params: chat_req.params.clone(),
        system_prompt: combined_system_prompt(chat_req),
        native_web_search: chat_req.native_web_search,
        supports_vision: chat_req.supports_vision,
        image_output: chat_req.image_output,
        discovered_max_output_tokens: chat_req.discovered_max_output_tokens,
        num_ctx: chat_req.num_ctx,
        tools_rejected: chat_req.tools_were_rejected(),
        captured_at: Utc::now(),
        rounds: vec![capture_round_snapshot(chat_req, round_index)],
        omitted_rounds: 0,
        truncated: false,
    };
    snapshot.sanitize_and_bound();
    snapshot
}

/// Persists `snapshot` for `message_id` off the async executor without ever failing the LLM turn.
pub(super) async fn save_request_snapshot(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    snapshot: MessageRequestSnapshot,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.save_message_request_snapshot(message_id, conversation_id, &snapshot)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "could not persist message request snapshot"
            );
        }
        Err(err) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "message request snapshot persistence task failed"
            );
        }
    }
}

/// Loads an existing persisted snapshot (if any) so resumed turns append rounds instead of
/// overwriting earlier captured rounds.
pub(super) async fn load_existing_request_snapshot(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Option<MessageRequestSnapshot> {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.get_message_request_snapshot(conversation_id, message_id)
    })
    .await
    {
        Ok(Ok(snap)) => snap,
        Ok(Err(err)) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "could not load existing message request snapshot before resume"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                message_id = %message_id,
                error = %err,
                "existing message request snapshot load task failed"
            );
            None
        }
    }
}

/// Loads the persisted request snapshot for `message_id` and sends it to `window_id` only.
pub(super) fn dispatch_load_message_request(
    state: &Arc<EngineState>,
    window_id: WindowId,
    request_seq: u64,
    conversation_id: ConversationId,
    message_id: MessageId,
) {
    let engine = Arc::clone(state);
    let store = Arc::clone(&state.store);
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            store.get_message_request_snapshot(conversation_id, message_id)
        })
        .await;
        let snapshot = match result {
            Ok(Ok(snap)) => snap.map(Box::new),
            Ok(Err(err)) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %err,
                    "could not load message request snapshot"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    message_id = %message_id,
                    error = %err,
                    "message request snapshot load task failed"
                );
                None
            }
        };
        engine.emit(CoreEvent::MessageRequestLoaded {
            window_id,
            request_seq,
            conversation_id,
            message_id,
            snapshot,
        });
    });
}
