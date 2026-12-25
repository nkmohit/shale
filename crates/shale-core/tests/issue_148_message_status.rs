//! Regression for issue #148: `MessageStatus::Error` must serialize, and rows
//! written before that fix (unit variants only) must still deserialize.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use shale_core::{MessageStatus, StopReason};

#[test]
fn every_message_status_variant_round_trips_through_json() {
    let cases = [
        MessageStatus::Pending,
        MessageStatus::Streaming,
        MessageStatus::Complete,
        MessageStatus::Cancelled,
        MessageStatus::EndedEarly(StopReason::OutputLimit),
        MessageStatus::EndedEarly(StopReason::ContextWindow),
        MessageStatus::EndedEarly(StopReason::ToolRoundLimit {
            limit: 10,
            skipped_calls: 2,
        }),
        MessageStatus::EndedEarly(StopReason::ContentFilter {
            provider_reason: "SAFETY".into(),
        }),
        MessageStatus::EndedEarly(StopReason::Other {
            provider_reason: "LANGUAGE".into(),
        }),
        MessageStatus::Error("authentication failed: Anthropic: API key is not configured".into()),
        MessageStatus::Error(String::new()),
        MessageStatus::Error("say \"hi\"\nline".into()),
    ];

    for status in cases {
        let json = serde_json::to_string(&status)
            .unwrap_or_else(|err| panic!("failed to serialize {status:?}: {err}"));
        let back: MessageStatus = serde_json::from_str(&json)
            .unwrap_or_else(|err| panic!("failed to deserialize {json}: {err}"));
        assert_eq!(back, status, "round trip via {json}");
    }

    assert_eq!(
        serde_json::to_value(MessageStatus::Error("boom".into())).unwrap(),
        serde_json::json!({"status": "error", "message": "boom"})
    );
    assert_eq!(
        serde_json::to_value(MessageStatus::EndedEarly(StopReason::OutputLimit)).unwrap(),
        serde_json::json!({"status": "ended_early", "message": {"reason": "output_limit"}})
    );
    assert_eq!(
        serde_json::to_value(MessageStatus::EndedEarly(StopReason::ToolRoundLimit {
            limit: 4,
            skipped_calls: 1,
        }))
        .unwrap(),
        serde_json::json!({
            "status": "ended_early",
            "message": {"reason": "tool_round_limit", "limit": 4, "skipped_calls": 1}
        })
    );
    assert!(
        MessageStatus::EndedEarly(StopReason::ToolRoundLimit {
            limit: 4,
            skipped_calls: 1,
        })
        .can_continue()
    );
    assert_eq!(
        StopReason::ToolRoundLimit {
            limit: 4,
            skipped_calls: 1,
        }
        .notice(),
        "Stopped: tool round limit reached (4); 1 tool call was not executed"
    );
    assert_eq!(
        StopReason::ToolRoundLimit {
            limit: 4,
            skipped_calls: 3,
        }
        .notice(),
        "Stopped: tool round limit reached (4); 3 tool calls were not executed"
    );
    assert_eq!(
        serde_json::to_value(MessageStatus::EndedEarly(StopReason::ContentFilter {
            provider_reason: "SAFETY".into(),
        }))
        .unwrap(),
        serde_json::json!({
            "status": "ended_early",
            "message": {"reason": "content_filter", "provider_reason": "SAFETY"}
        })
    );
    for (status, name) in [
        (MessageStatus::Pending, "pending"),
        (MessageStatus::Streaming, "streaming"),
        (MessageStatus::Complete, "complete"),
        (MessageStatus::Cancelled, "cancelled"),
    ] {
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"status": name})
        );
    }
}

#[test]
fn legacy_unit_status_json_still_deserializes() {
    let legacy = [
        (r#"{"status":"pending"}"#, MessageStatus::Pending),
        (r#"{"status":"streaming"}"#, MessageStatus::Streaming),
        (r#"{"status":"complete"}"#, MessageStatus::Complete),
        (r#"{"status":"cancelled"}"#, MessageStatus::Cancelled),
    ];
    for (json, expected) in legacy {
        let parsed: MessageStatus = serde_json::from_str(json)
            .unwrap_or_else(|err| panic!("legacy status {json} failed to load: {err}"));
        assert_eq!(parsed, expected);
    }
}
