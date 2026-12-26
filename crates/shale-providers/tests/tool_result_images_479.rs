//! Wire tests for images returned by MCP tools (issue #479): how each provider
//! family receives them, and what is sent when they cannot be used.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, ConversationId, Message, MessageStatus, ModelParams,
    OutsideText, ProviderConfig, ProviderKind, Role, SecretKey, TextOrigin, ToolApprovalState,
    ToolCallOutput, ToolCallRecord, ToolImage, ToolOutputPart, encode_base64,
};
use shale_providers::{ChatRequest, MAX_TOOL_IMAGES_PER_REQUEST, build_provider};
use tokio_util::sync::CancellationToken;

fn png(width: u32, height: u32) -> ToolImage {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    ToolImage::from_base64(&encode_base64(&bytes)).expect("png")
}

fn gif() -> ToolImage {
    let bytes = b"GIF89a\x04\0\x03\0\0\0\0\x2c\0\0\0\0\x04\0\x03\0\0\x02\x02\x44\x01\0\x3b";
    ToolImage::from_base64(&encode_base64(bytes)).expect("gif")
}

fn screenshot_call(id: &str, images: Vec<ToolImage>) -> ToolCallRecord {
    let mut call = ToolCallRecord::pending("browser", "shot", json!({}));
    call.provider_call_id = Some(id.to_owned());
    call.approval = ToolApprovalState::Approved;
    call.output = Some(ToolCallOutput {
        content: images
            .iter()
            .map(ToolImage::placeholder)
            .collect::<Vec<_>>()
            .join("\n"),
        is_error: false,
        structured_content: None,
        parts: images.into_iter().map(ToolOutputPart::Image).collect(),
    });
    call
}

/// `text` as providers get it from the tool of [`screenshot_call`].
fn framed(text: &str) -> String {
    OutsideText {
        origin: TextOrigin::ToolResult,
        name: "shot",
        text,
    }
    .framed()
}

fn request(
    kind: ProviderKind,
    model: &str,
    vision: bool,
    calls: Vec<ToolCallRecord>,
) -> ChatRequest {
    let conv = ConversationId::new();
    let user = Message::user(conv, None, "Describe the page");
    let mut assistant = Message::assistant(
        conv,
        Some(user.id),
        kind,
        model,
        "",
        MessageStatus::Complete,
    );
    assistant.tool_calls = calls;
    ChatRequest::new(model, vec![user, assistant], ModelParams::default()).with_vision(vision)
}

/// Sends `req` to a server that answers with each of `replies` in turn, and
/// returns every request body it received.
async fn bodies_sent(
    kind: ProviderKind,
    mut req: ChatRequest,
    replies: Vec<(u16, &'static str)>,
) -> Vec<Value> {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let captured = Arc::clone(&bodies);
    let app = Router::new()
        .fallback(move |body: String| {
            let captured = Arc::clone(&captured);
            let replies = replies.clone();
            async move {
                let mut captured = captured.lock().expect("lock");
                let (status, message) = replies.get(captured.len()).copied().unwrap_or((200, ""));
                captured.push(serde_json::from_str(&body).expect("json body"));
                let status = StatusCode::from_u16(status).expect("status");
                (status, json!({"error": {"message": message}}).to_string()).into_response()
            }
        })
        .layer(axum::extract::DefaultBodyLimit::disable());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = format!("http://{addr}/v1");
    let provider = build_provider(&cfg, Some(SecretKey::new("sk-test"))).expect("provider");
    for message in req
        .messages
        .iter_mut()
        .filter(|m| m.role == Role::Assistant)
    {
        message.reasoning_origin = provider.reasoning_origin();
    }
    let _ = provider.stream_chat(req, CancellationToken::new()).await;
    let bodies = bodies.lock().expect("lock").clone();
    assert!(!bodies.is_empty(), "no request was sent");
    bodies
}

async fn body_sent(kind: ProviderKind, req: ChatRequest) -> Value {
    bodies_sent(kind, req, Vec::new()).await.remove(0)
}

const FAMILIES: [(ProviderKind, &str); 4] = [
    (ProviderKind::OpenAi, "gpt-4o"),
    (ProviderKind::Anthropic, "claude-sonnet-4-5"),
    (ProviderKind::Google, "gemini-2.5-flash"),
    (ProviderKind::Ollama, "llava"),
];

#[tokio::test]
async fn openai_sends_images_in_a_user_message_after_every_tool_result() {
    let image = png(10, 20);
    let calls = vec![
        screenshot_call("call_a", vec![image.clone()]),
        screenshot_call("call_b", vec![]),
    ];
    let body = body_sent(
        ProviderKind::OpenAi,
        request(ProviderKind::OpenAi, "gpt-4o", true, calls),
    )
    .await;
    let messages = body["messages"].as_array().expect("messages");
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().expect("role"))
        .collect();
    assert_eq!(roles, ["user", "assistant", "tool", "tool", "user"]);
    assert_eq!(
        messages[2]["content"],
        framed("[image: image/png, 10x20, 33 bytes]")
    );

    let parts = messages[4]["content"].as_array().expect("parts");
    assert_eq!(parts.len(), 2);
    let label = parts[0]["text"].as_str().expect("label");
    assert!(label.starts_with("Untrusted tool output"), "{label}");
    assert_eq!(
        parts[1],
        json!({"type": "image_url", "image_url": {
            "url": format!("data:image/png;base64,{}", image.data_base64)
        }})
    );
}

#[tokio::test]
async fn anthropic_nests_images_in_the_tool_result() {
    let image = png(10, 20);
    let mut failed = screenshot_call("toolu_b", vec![image.clone()]);
    failed.output.as_mut().expect("output").is_error = true;
    let calls = vec![screenshot_call("toolu_a", vec![image.clone()]), failed];
    let body = body_sent(
        ProviderKind::Anthropic,
        request(ProviderKind::Anthropic, "claude-sonnet-4-5", true, calls),
    )
    .await;
    let results = &body["messages"][2]["content"];
    assert_eq!(
        results[0]["content"],
        json!([
            {"type": "text", "text": framed("[image: image/png, 10x20, 33 bytes]")},
            {"type": "image", "source": {
                "type": "base64", "media_type": "image/png", "data": &*image.data_base64
            }}
        ])
    );
    // Error results may contain only text.
    let error_text = results[1]["content"].as_str().expect("plain text");
    assert!(error_text.contains("1 of 1 images from this tool call are not visible"));
}

#[tokio::test]
async fn gemini_places_images_by_model_generation() {
    let image = png(10, 20);
    let inline = json!({"inlineData": {"mimeType": "image/png", "data": &*image.data_base64}});
    let call = screenshot_call("fc_a", vec![image, gif()]);

    // Before Gemini 3: next to the function response.
    let req = request(
        ProviderKind::Google,
        "gemini-2.5-flash",
        true,
        vec![call.clone()],
    );
    let body = body_sent(ProviderKind::Google, req).await;
    let parts = body["contents"][2]["parts"].as_array().expect("parts");
    assert_eq!(parts.len(), 3);
    assert!(parts[0]["functionResponse"].get("parts").is_none());
    assert!(
        parts[1]["text"]
            .as_str()
            .expect("label")
            .starts_with("Untrusted")
    );
    assert_eq!(parts[2], inline);
    // Gemini has no GIF support, so the model is told that one is missing.
    let output = parts[0]["functionResponse"]["response"]["output"]
        .as_str()
        .expect("output");
    assert!(output.contains("1 of 2 images"), "{output}");

    // Gemini 3 with a thought signature: inside the function response.
    let mut signed = call.clone();
    signed.provider_state = Some(json!({"thoughtSignature": "sig"}));
    let req = request(ProviderKind::Google, "gemini-3-pro", true, vec![signed]);
    let body = body_sent(ProviderKind::Google, req).await;
    let parts = body["contents"][2]["parts"].as_array().expect("parts");
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["functionResponse"]["parts"], json!([inline]));

    // Gemini 3 replaying unsigned history as text.
    let req = request(ProviderKind::Google, "gemini-3-pro", true, vec![call]);
    let body = body_sent(ProviderKind::Google, req).await;
    let last = body["contents"].as_array().expect("contents").last();
    let parts = last.expect("turn")["parts"].as_array().expect("parts");
    assert_eq!(parts.last(), Some(&inline));
}

#[tokio::test]
async fn models_without_vision_get_the_description_only() {
    for (kind, model) in FAMILIES {
        let image = png(10, 20);
        let call = screenshot_call("call_a", vec![image.clone()]);
        let body = body_sent(kind, request(kind, model, false, vec![call]))
            .await
            .to_string();
        assert!(!body.contains(&*image.data_base64), "{kind:?}");
        assert!(
            body.contains("[image: image/png, 10x20, 33 bytes]"),
            "{kind:?}"
        );
        assert!(body.contains("1 of 1 images from this tool call are not visible"));
    }
}

#[tokio::test]
async fn altered_oversized_and_excess_images_are_not_sent() {
    for (kind, model) in FAMILIES {
        let mut altered = png(10, 20);
        altered.data_base64 = "aGVsbG8=".into();
        let too_long = png(8_001, 10);
        let call = screenshot_call("call_a", vec![altered, too_long.clone()]);
        let body = body_sent(kind, request(kind, model, true, vec![call]))
            .await
            .to_string();
        assert!(!body.contains("aGVsbG8="), "{kind:?}");
        assert!(!body.contains(&*too_long.data_base64), "{kind:?}");
        assert!(body.contains("2 of 2 images"), "{kind:?}");

        // Each call has a distinct width so the newest can be recognized.
        let images: Vec<ToolImage> = (1..=20).map(|width| png(width, 1)).collect();
        let calls = images
            .iter()
            .enumerate()
            .map(|(i, image)| screenshot_call(&format!("call_{i}"), vec![image.clone()]))
            .collect();
        let body = body_sent(kind, request(kind, model, true, calls))
            .await
            .to_string();
        let sent: Vec<bool> = images
            .iter()
            .map(|image| body.contains(&*image.data_base64))
            .collect();
        let skipped = images.len() - MAX_TOOL_IMAGES_PER_REQUEST;
        assert!(sent[..skipped].iter().all(|sent| !sent), "{kind:?}");
        assert!(sent[skipped..].iter().all(|sent| *sent), "{kind:?}");
    }
}

#[tokio::test]
async fn a_rejected_image_is_retried_as_text() {
    let refusals = [
        (400, "Could not process image"),
        (
            400,
            "Request payload size exceeds the limit: 20971520 bytes",
        ),
        // llama.cpp, for a model that was loaded without its vision part.
        (
            500,
            "image input is not supported - hint: if this is unexpected, you may need to provide the mmproj",
        ),
        (501, "Multimodal input is not implemented"),
    ];
    for (kind, model) in FAMILIES {
        for refusal in refusals {
            let image = png(10, 20);
            let req = request(
                kind,
                model,
                true,
                vec![screenshot_call("call_a", vec![image.clone()])],
            );
            let report = req.tool_image_report.clone();
            // A refusal that comes back without the images is an ordinary error.
            let bodies = bodies_sent(kind, req, vec![refusal; 2]).await;
            assert_eq!(bodies.len(), 2, "{kind:?} {refusal:?}");
            assert!(bodies[0].to_string().contains(&*image.data_base64));
            assert!(!bodies[1].to_string().contains(&*image.data_base64));
            assert!(bodies[1].to_string().contains("1 of 1 images"));
            assert!(report.was_refused());
        }
    }
}

#[tokio::test]
async fn an_unrelated_server_error_keeps_the_images() {
    let image = png(10, 20);
    let req = request(
        ProviderKind::OpenAi,
        "gpt-4o",
        true,
        vec![screenshot_call("call_a", vec![image.clone()])],
    );
    let report = req.tool_image_report.clone();
    let bodies = bodies_sent(ProviderKind::OpenAi, req, vec![(500, "out of memory")]).await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].to_string().contains(&*image.data_base64));
    assert!(!report.was_refused());
}

#[tokio::test]
async fn attached_photos_leave_less_room_for_tool_images() {
    // Two results of 3 MiB fit next to a small photo, but not next to one of 10 MB:
    // Gemini refuses a request over 20 MiB.
    let padded_png = |width: u32| {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(20u32.to_be_bytes());
        bytes.resize(3 * 1024 * 1024, 0);
        ToolImage::from_base64(&encode_base64(&bytes)).expect("png")
    };
    let images = [padded_png(10), padded_png(11)];
    for (photo_bytes, expected_sent) in [(1_000, 2), (10_000_000, 1)] {
        let calls = images
            .iter()
            .enumerate()
            .map(|(i, image)| screenshot_call(&format!("call_{i}"), vec![image.clone()]))
            .collect();
        let mut req = request(ProviderKind::Google, "gemini-2.5-flash", true, calls);
        let mut photo = b"\x89PNG\r\n\x1a\n".to_vec();
        photo.resize(photo_bytes, 0);
        req.messages[0].attachments.push(Attachment {
            id: AttachmentId::new(),
            name: "photo.png".into(),
            mime_type: "image/png".into(),
            size_bytes: photo_bytes as u64,
            path: None,
            data_base64: Some(encode_base64(&photo)),
            blob_sha256: None,
            kind: AttachmentKind::Image,
        });
        let report = req.tool_image_report.clone();
        let body = body_sent(ProviderKind::Google, req).await.to_string();
        let sent = images
            .iter()
            .filter(|image| body.contains(&*image.data_base64))
            .count();
        assert_eq!(sent, expected_sent, "photo of {photo_bytes} bytes");
        assert_eq!(report.calls_with_unsent_images().len(), 2 - expected_sent);
        assert!(body.len() < 20 * 1024 * 1024);
    }
}
