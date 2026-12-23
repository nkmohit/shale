//! The environment of an MCP subprocess must never contain Shale's own
//! secrets. This test lives in its own binary because it mutates the process
//! environment, which is only sound before other threads exist.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use shale_core::ToolCallRecord;
use shale_mcp::McpManager;
use support::StdioFixture;

async fn env_of(manager: &McpManager, name: &str) -> String {
    let id = manager
        .request_approval(ToolCallRecord::pending(
            "ref",
            "get_env",
            json!({"name": name}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap()
        .content
}

#[test]
fn stdio_subprocess_does_not_inherit_provider_api_keys() {
    // SAFETY: this is the only test in this binary and it mutates the
    // environment before the async runtime (and its threads) exists.
    unsafe {
        std::env::set_var("OPENAI_API_KEY", "sk-test-openai");
        std::env::set_var("ANTHROPIC_API_KEY", "sk-test-anthropic");
        std::env::set_var("GEMINI_API_KEY", "test-gemini");
        std::env::set_var("SHALE_UNRELATED_PARENT_VAR", "parent-only");
        std::env::set_var("LC_ALL", "C");
    }
    assert!(std::env::var("OPENAI_API_KEY").is_ok());

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let fx = StdioFixture::new();
            let env =
                BTreeMap::from([("SHALE_TEST_CONFIGURED".to_owned(), "configured".to_owned())]);
            let config = fx.config_with_env("ref", &[], env);
            let manager = McpManager::new();
            manager.upsert_server(config).await;
            manager.connect("ref").await.unwrap();

            for secret in [
                "OPENAI_API_KEY",
                "ANTHROPIC_API_KEY",
                "GEMINI_API_KEY",
                "SHALE_UNRELATED_PARENT_VAR",
            ] {
                assert_eq!(env_of(&manager, secret).await, "<unset>", "{secret} leaked");
            }
            assert_eq!(
                env_of(&manager, "SHALE_TEST_CONFIGURED").await,
                "configured"
            );
            // Safe host variables are still forwarded.
            assert_eq!(env_of(&manager, "LC_ALL").await, "C");
            assert_ne!(env_of(&manager, "PATH").await, "<unset>");
            manager.shutdown().await;
        });
}
