#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::time::{Duration, Instant};

use serde_json::json;
use shale_core::ToolCallRecord;
use shale_mcp::{DEFAULT_CALL_TIMEOUT, MAX_CALL_TIMEOUT, McpManager};
use support::StdioFixture;

#[tokio::test]
async fn custom_per_server_timeout_overrides_default_60s() {
    let fx = StdioFixture::new();
    let mut cfg = fx.config("slow-server", &[]);
    cfg.tool_timeout_secs = Some(1);

    let manager = McpManager::new();
    manager.upsert_server(cfg).await;
    assert_eq!(
        manager.call_timeout_for_server("slow-server"),
        Duration::from_secs(1)
    );
    manager.connect("slow-server").await.unwrap();

    // Sleep 4s on the server while passing DEFAULT_CALL_TIMEOUT (60s).
    // The server's 1s override must cut the call off well before 4s.
    let id = manager
        .request_approval(ToolCallRecord::pending(
            "slow-server",
            "sleep",
            json!({ "ms": 4000 }),
        ))
        .unwrap();
    manager.approve(id).unwrap();

    let started = Instant::now();
    let finished = manager
        .await_and_execute(id, DEFAULT_CALL_TIMEOUT)
        .await
        .unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(3500),
        "expected per-server 1s timeout to override 60s default, elapsed={elapsed:?}"
    );
    let output = finished.output.expect("tool output");
    assert!(output.is_error, "expected timeout error output: {output:?}");
    assert!(
        output.content.contains("timed out"),
        "expected timeout message, got: {}",
        output.content
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn server_call_timeout_defaults_and_clamps_bounds() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();

    // Unknown server falls back to 60s default.
    assert_eq!(
        manager.call_timeout_for_server("unknown"),
        DEFAULT_CALL_TIMEOUT
    );

    // Unset timeout falls back to 60s default.
    let default_cfg = fx.config("default-srv", &[]);
    manager.upsert_server(default_cfg).await;
    assert_eq!(
        manager.call_timeout_for_server("default-srv"),
        DEFAULT_CALL_TIMEOUT
    );

    // Zero clamps up to 1s minimum.
    let mut zero_cfg = fx.config("zero-srv", &[]);
    zero_cfg.tool_timeout_secs = Some(0);
    manager.upsert_server(zero_cfg).await;
    assert_eq!(
        manager.call_timeout_for_server("zero-srv"),
        Duration::from_secs(1)
    );

    // Custom in-range value is honoured verbatim.
    let mut custom_cfg = fx.config("custom-srv", &[]);
    custom_cfg.tool_timeout_secs = Some(180);
    manager.upsert_server(custom_cfg).await;
    assert_eq!(
        manager.call_timeout_for_server("custom-srv"),
        Duration::from_secs(180)
    );

    // Excessive value clamps down to 600s max.
    let mut huge_cfg = fx.config("huge-srv", &[]);
    huge_cfg.tool_timeout_secs = Some(9_999);
    manager.upsert_server(huge_cfg).await;
    assert_eq!(
        manager.call_timeout_for_server("huge-srv"),
        MAX_CALL_TIMEOUT
    );

    manager.shutdown().await;
}
