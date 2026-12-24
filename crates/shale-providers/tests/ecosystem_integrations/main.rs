//! Comprehensive unit and wire integration tests for the expanded provider
//! presets catalog, strict-loopback local runtime discovery, and read-only
//! external desktop/IDE config importers.
//!
//! All network tests run exclusively against ephemeral `127.0.0.1:0` `axum`
//! mock servers with zero external network access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::{Duration, Instant};

use axum::Router;

use axum::body::Body;

use axum::http::{HeaderMap, StatusCode};

use axum::response::Response;

use axum::routing::{get, post};

use serde_json::json;

use shale_core::mcp::McpTransport;

use shale_core::provider::{ProviderKind, SecretKey};

use shale_providers::{
    ExternalAppKind, ImportedMcpTransport, LocalProbeKind, LocalRuntimeTarget,
    MAX_CONFIG_IMPORT_BYTES, PresetCategory, ProviderError, TargetPlatform, azure_openai_base_url,
    build_provider, builtin_provider_presets, cloudflare_ai_gateway_base_url,
    default_external_config_paths, default_local_runtime_targets,
    detect_and_import_external_config, discover_local_runtimes, discover_local_runtimes_at,
    external_config_path_from_env, external_config_paths_for_platform, find_provider_preset,
    find_provider_preset_by_url, import_claude_desktop_mcp_json, import_continue_config,
    import_continue_config_json, import_cursor_mcp_json, import_vscode_mcp_json,
    import_zed_settings_json, is_endpoint_keychain_account, is_secret_env_key,
    is_secret_header_name, looks_like_secret_value, presets_by_category, read_api_key_with,
    validate_loopback_probe_url,
};

mod app_importers;
mod continue_yaml;
mod dispatcher_and_security;
mod local_discovery;
mod presets;

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}
