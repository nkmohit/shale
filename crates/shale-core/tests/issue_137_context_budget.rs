//! Regression tests for GitHub Issue #137:
//! context-budget estimator must not count prior-turn reasoning tokens or raw
//! binary/image file bytes that are never sent verbatim to the model.

use shale_core::{
    Attachment, AttachmentId, AttachmentKind, BudgetStatus, CompactionConfig, ConversationId,
    IMAGE_ATTACHMENT_ESTIMATE_TOKENS, ImageTokenRule, MAX_INLINE_TEXT_ATTACHMENT_BYTES, Message,
    MessageStatus, ProviderKind, ToolCallRecord, calculate_context_budget,
    estimate_attachment_tokens, estimate_context_usage, estimate_message_tokens, estimate_tokens,
    plan_branch_compaction_for_budget,
};

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);

        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn make_attachment(
    kind: AttachmentKind,
    name: &str,
    mime_type: &str,
    size_bytes: u64,
    data_base64: Option<String>,
) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.into(),
        mime_type: mime_type.into(),
        kind,
        size_bytes,
        path: Some(name.into()),
        data_base64,
        blob_sha256: None,
    }
}

#[test]
fn prior_turn_reasoning_is_excluded_from_message_and_context_budget() {
    let conv = ConversationId::new();
    let user = Message::user(conv, None, "Summarize our deployment checklist.");

    let huge_reasoning = "step by step chain of thought analysis ".repeat(4_000);
    assert!(estimate_tokens(&huge_reasoning) > 20_000);

    for status in [
        MessageStatus::Complete,
        MessageStatus::Cancelled,
        MessageStatus::Error("network reset".into()),
    ] {
        let without_reasoning = Message::assistant(
            conv,
            Some(user.id),
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            "Here is the concise three-step checklist.",
            status.clone(),
        );
        let mut with_reasoning = without_reasoning.clone();
        with_reasoning.reasoning = Some(huge_reasoning.clone());

        assert_eq!(
            estimate_message_tokens(&with_reasoning),
            estimate_message_tokens(&without_reasoning),
            "prior-turn reasoning must not count for status {status:?}"
        );

        let usage_without = estimate_context_usage(&[&user, &without_reasoning], 16_000);
        let usage_with = estimate_context_usage(&[&user, &with_reasoning], 16_000);
        assert_eq!(usage_with.used_tokens, usage_without.used_tokens);
        assert!(!usage_with.is_over_budget());

        let budget = calculate_context_budget(
            Some("You are a helpful assistant."),
            &[&user, &with_reasoning],
            "Next question?",
            &[],
            16_000,
        );
        assert_eq!(budget.status, BudgetStatus::Healthy);
        assert!(!budget.is_over_budget());
        assert!(!budget.should_suggest_compaction());
    }
}

/// Issue #444: finished tool rounds send their reasoning again on later requests.
#[test]
fn replayed_tool_round_reasoning_is_counted_once_per_round() {
    let text = "Check the config file before answering the question.";
    let details = serde_json::json!([{ "type": "reasoning.text", "text": text }]);
    for state in [
        serde_json::json!({ "reasoning_content": text }),
        serde_json::json!({ "reasoning_details": details }),
        // The same reasoning in two forms.
        serde_json::json!({ "reasoning": text, "reasoning_details": details }),
    ] {
        let mut msg = Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::OpenRouter,
            "anthropic/claude-sonnet-4",
            "Done.",
            MessageStatus::Complete,
        );
        msg.reasoning = Some(text.into());
        for _ in 0..2 {
            msg.tool_calls
                .push(ToolCallRecord::pending("fs", "read", serde_json::json!({})));
        }
        let without_state = estimate_message_tokens(&msg);
        msg.tool_calls[0].provider_state = Some(state);
        assert_eq!(
            estimate_message_tokens(&msg),
            without_state + estimate_tokens(text)
        );

        // While streaming, `reasoning` already includes every round.
        msg.status = MessageStatus::Streaming;
        assert_eq!(
            estimate_message_tokens(&msg),
            without_state + estimate_tokens(text)
        );
    }
}

#[test]
fn in_flight_reasoning_is_counted_while_streaming_or_pending() {
    let conv = ConversationId::new();
    let reasoning_text = "Evaluating edge cases before emitting the final answer.";
    let expected_reasoning_tokens = estimate_tokens(reasoning_text);

    for status in [MessageStatus::Pending, MessageStatus::Streaming] {
        let mut msg = Message::assistant(
            conv,
            None,
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            "Partial answer.",
            status.clone(),
        );
        let base_tokens = estimate_message_tokens(&msg);

        msg.reasoning = Some(reasoning_text.into());
        let streaming_tokens = estimate_message_tokens(&msg);
        assert_eq!(
            streaming_tokens,
            base_tokens + expected_reasoning_tokens,
            "in-flight reasoning should count for status {status:?}"
        );

        // Once generation completes, historical reasoning drops out of the next-turn prompt budget.
        msg.status = MessageStatus::Complete;
        assert_eq!(estimate_message_tokens(&msg), base_tokens);
    }
}

#[test]
fn four_megabyte_pdf_and_binary_attachments_do_not_inflate_budget_or_trigger_compaction() {
    let conv = ConversationId::new();
    let mut u1 = Message::user(conv, None, "Please review this attached specification.");
    // Metadata-only 4 MB PDF (previously estimated as 4_000_000 / 4 = 1_000_000 tokens).
    u1.attachments.push(make_attachment(
        AttachmentKind::File,
        "architecture-spec.pdf",
        "application/pdf",
        4_000_000,
        None,
    ));
    let a1 = Message::assistant(
        conv,
        Some(u1.id),
        ProviderKind::OpenAi,
        "gpt-5",
        "Sure, let me know which section you want to discuss.",
        MessageStatus::Complete,
    );

    // Also stage a 4 MB binary PDF (with NUL / non-UTF-8 bytes) and a 10 MB ZIP archive.
    let binary_pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n\x00\x01binary stream payload";
    let draft_attachments = vec![
        make_attachment(
            AttachmentKind::File,
            "report.pdf",
            "application/pdf",
            4_000_000,
            Some(base64_encode(binary_pdf)),
        ),
        make_attachment(
            AttachmentKind::File,
            "bundle.zip",
            "application/zip",
            10_000_000,
            None,
        ),
        make_attachment(
            AttachmentKind::File,
            "recording.mp4",
            "video/mp4",
            50_000_000,
            None,
        ),
        make_attachment(
            AttachmentKind::File,
            "blob.bin",
            "application/octet-stream",
            8_000_000,
            None,
        ),
    ];

    for att in &draft_attachments {
        assert_eq!(
            estimate_attachment_tokens(att),
            0,
            "binary attachment `{}` ({}) must not count raw bytes",
            att.name,
            att.mime_type
        );
    }

    let budget = calculate_context_budget(
        Some("You are a helpful assistant."),
        &[&u1, &a1],
        "Any concerns in section 2?",
        &draft_attachments,
        128_000,
    );
    assert_eq!(budget.breakdown.attachment_tokens, 0);
    assert_eq!(budget.status, BudgetStatus::Healthy);
    assert!(!budget.is_over_budget());
    assert!(!budget.should_suggest_compaction());
    assert!(budget.used_tokens < 200);

    // Compaction planner must not falsely recommend compacting a small thread with a 4 MB PDF.
    let mut turns = vec![u1, a1];
    for i in 0..6 {
        let m = Message::user(conv, None, format!("Follow-up {i}"));
        turns.push(m);
    }
    let refs: Vec<&Message> = turns.iter().collect();
    let plan = plan_branch_compaction_for_budget(&refs, &[], 128_000, &CompactionConfig::default());
    assert!(!plan.should_compact());
    assert!(plan.tokens_before < 500);
}

#[test]
fn image_attachments_use_vision_tile_estimate_not_raw_bytes() {
    let large_png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xFF];
    let img_with_data = make_attachment(
        AttachmentKind::Image,
        "screenshot.png",
        "image/png",
        15_000_000,
        Some(base64_encode(&large_png_bytes)),
    );
    let img_metadata_only = make_attachment(
        AttachmentKind::Image,
        "photo.jpg",
        "image/jpeg",
        20_000_000,
        None,
    );
    let file_with_image_mime = make_attachment(
        AttachmentKind::File,
        "diagram.webp",
        "image/webp",
        12_000_000,
        None,
    );

    // The header is cut off, so the size is unknown and the estimate errs on the high side
    // (#557), but it still does not follow the 15 MB of raw data.
    let unknown_size = estimate_attachment_tokens(&img_with_data);
    assert_eq!(unknown_size, ImageTokenRule::default().tokens(None));
    assert!((1_000..10_000).contains(&unknown_size));
    assert_eq!(
        estimate_attachment_tokens(&img_metadata_only),
        IMAGE_ATTACHMENT_ESTIMATE_TOKENS
    );
    assert_eq!(
        estimate_attachment_tokens(&file_with_image_mime),
        IMAGE_ATTACHMENT_ESTIMATE_TOKENS
    );
}

#[test]
fn attachments_without_data_or_path_count_nothing() {
    // Imported chats keep only the name and size; the text is in the message itself.
    for (kind, name, mime_type) in [
        (AttachmentKind::File, "paste.txt", "text/plain"),
        (AttachmentKind::Image, "photo.png", "image/png"),
    ] {
        let mut record = make_attachment(kind, name, mime_type, 100_000, None);
        assert!(estimate_attachment_tokens(&record) > 0);
        record.path = None;
        assert_eq!(estimate_attachment_tokens(&record), 0, "{name}");
    }
}

#[test]
fn text_attachments_estimate_from_decoded_text_and_respect_inline_cap() {
    let source = "fn main() {\n    println!(\"hello world\");\n}\n";
    let with_inline_text = make_attachment(
        AttachmentKind::File,
        "main.rs",
        "text/plain; charset=utf-8",
        // Inflated/stale size_bytes must be ignored when inline base64 text is present.
        4_000_000,
        Some(base64_encode(source.as_bytes())),
    );
    let expected = estimate_tokens("main.rs") + estimate_tokens(source);
    assert_eq!(estimate_attachment_tokens(&with_inline_text), expected);

    // Metadata-only huge text file is capped at MAX_INLINE_TEXT_ATTACHMENT_BYTES (512 KiB).
    let huge_text_metadata = make_attachment(
        AttachmentKind::File,
        "huge.log",
        "text/plain",
        20_000_000,
        None,
    );
    let max_expected = estimate_tokens("huge.log") + (MAX_INLINE_TEXT_ATTACHMENT_BYTES / 4);
    assert_eq!(
        estimate_attachment_tokens(&huge_text_metadata),
        max_expected
    );

    // Structured text MIME types and extension fallback when MIME is empty.
    let json_att = make_attachment(
        AttachmentKind::File,
        "config.json",
        "application/json",
        4_000,
        None,
    );
    assert_eq!(
        estimate_attachment_tokens(&json_att),
        estimate_tokens("config.json") + 1_000
    );

    let ext_fallback = make_attachment(AttachmentKind::File, "lib.rs", "", 4_000, None);
    assert_eq!(
        estimate_attachment_tokens(&ext_fallback),
        estimate_tokens("lib.rs") + 1_000
    );

    // Invalid base64 or invalid UTF-8 never panics and yields 0 tokens.
    let bad_b64 = make_attachment(
        AttachmentKind::File,
        "corrupt.txt",
        "text/plain",
        4_000,
        Some("!!!not-valid-base64!!!".into()),
    );
    assert_eq!(estimate_attachment_tokens(&bad_b64), 0);

    let non_utf8 = make_attachment(
        AttachmentKind::File,
        "latin1.txt",
        "text/plain",
        4_000,
        Some(base64_encode(&[0xFF, 0xFE, 0x80, 0x81])),
    );
    assert_eq!(estimate_attachment_tokens(&non_utf8), 0);
}
