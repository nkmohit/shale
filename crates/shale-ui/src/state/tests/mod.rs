mod arena;
mod chat;
mod composer;
mod context_budget;
mod find;
mod knowledge;
mod message_text;
mod notifications;
mod overlays;
mod perf;
mod providers;
mod quick_ask;
mod settings;
mod sidebar;
mod windows;

use shale_core::{
    AssistantPreset, Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId,
    ConversationTree, CoreEvent, Message, MessageId, MessageStatus, ModelInfo, ProviderKind,
    builtin_presets,
};

use super::ShaleUiState;

fn sample_model(id: &str, provider_kind: ProviderKind) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        display_name: id.into(),
        provider_kind,
        context_window: 128_000,
        max_output_tokens: 8_192,
        supports_vision: Some(false),
        supports_tools: true,
        supports_reasoning: false,
        supports_image_output: false,
        pricing: None,
    }
}

fn code_reviewer_preset() -> AssistantPreset {
    builtin_presets()
        .into_iter()
        .find(|p| p.name == "Code Reviewer")
        .expect("built-in Code Reviewer preset")
}

fn window_state() -> ShaleUiState {
    ShaleUiState {
        multi_window_scoped: true,
        providers_loaded: true,
        ..ShaleUiState::default()
    }
}

fn test_image(name: &str, bytes: usize) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: bytes as u64,
        path: None,
        data_base64: Some("A".repeat(bytes.div_ceil(3) * 4)),
        blob_sha256: None,
    }
}

/// Loads a two-message thread whose assistant reply is mid-stream with the given text.
fn streaming_state(
    content: &str,
    reasoning: Option<&str>,
) -> (ShaleUiState, ConversationId, MessageId) {
    let conv = Conversation::new("Streaming tokens");
    let conv_id = conv.id;
    let user = Message::user(conv_id, None, "Explain incremental estimates.");
    let mut reply = Message::assistant(
        conv_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        content,
        MessageStatus::Streaming,
    );
    reply.reasoning = reasoning.map(str::to_owned);
    let reply_id = reply.id;
    let mut state = ShaleUiState::default();
    state.apply_core_event(CoreEvent::ConversationLoaded {
        tree: Box::new(ConversationTree::from_messages(conv, vec![user, reply]).expect("tree")),
    });
    (state, conv_id, reply_id)
}

fn test_text_attachment(name: &str, body: &str) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        kind: AttachmentKind::TextSnippet,
        name: name.to_owned(),
        mime_type: "text/plain".to_owned(),
        size_bytes: body.len() as u64,
        path: None,
        data_base64: Some(shale_core::encode_base64(body.as_bytes())),
        blob_sha256: None,
    }
}
