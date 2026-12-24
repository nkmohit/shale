//! Configured credentials must not reach `tracing` output or error messages,
//! whichever way a server repeats them (#431, #601).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use serde_json::{Value, json};
use shale_core::McpTransport;
use shale_mcp::{ClientOptions, McpClient, McpManager};
use support::{StdioFixture, eventually, http_config};
use tracing_subscriber::fmt::MakeWriter;

/// Log output of the whole test binary. Tests use distinct secrets.
#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl CapturedLog {
    fn install() -> Self {
        static LOG: OnceLock<CapturedLog> = OnceLock::new();
        LOG.get_or_init(|| {
            let log = Self::default();
            tracing_subscriber::fmt()
                .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
                .with_ansi(false)
                .with_writer(log.clone())
                .init();
            log
        })
        .clone()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for CapturedLog {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

#[tokio::test]
async fn stdio_logs_never_contain_env_or_argument_credentials() {
    let log = CapturedLog::install();
    let fx = StdioFixture::new();
    let config = fx.config_with_env(
        "leaky-stdio",
        &[
            "--leak-env",
            "API_TOKEN",
            "--api-key",
            "argcanary-fake-key",
            "postgresql://admin:dsncanary-fake-pw@db/prod",
        ],
        BTreeMap::from([("API_TOKEN".to_owned(), "envcanary-fake-token".to_owned())]),
    );
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .unwrap();

    let logged = eventually(Duration::from_secs(10), || {
        let text = log.text();
        text.contains("mcp server log server=leaky-stdio")
            && text.contains("skipping non-json-rpc stdout line")
            && !client.diagnostics().is_empty()
    })
    .await;
    assert!(logged, "expected log lines are missing: {}", log.text());

    let diagnostics = client.diagnostics().join("\n");
    for text in [log.text(), diagnostics] {
        // The prefixes also catch a secret that was cut before scrubbing.
        for canary in ["envcanary", "argcanary", "dsncanary"] {
            assert!(!text.contains(canary), "leaked {canary}: {text}");
        }
    }
    client.close().await;
}

/// Repeats the received `Authorization` header in a log notification.
async fn leaky_endpoint(headers: HeaderMap, Json(message): Json<Value>) -> Response {
    let auth = headers["authorization"].to_str().unwrap().to_owned();
    let id = message["id"].clone();
    match message["method"].as_str() {
        Some("initialize") => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "leaky", "version": "0"}
            }
        }))
        .into_response(),
        Some("tools/list") => Json(json!([
            {
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {"data": {"auth": auth, "padding": "p".repeat(8 * 1024)}}
            },
            {"jsonrpc": "2.0", "id": id, "result": {"tools": []}}
        ]))
        .into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

/// Fails with a body whose 512-byte preview cuts through the credential.
async fn failing_endpoint(headers: HeaderMap) -> Response {
    let auth = headers["authorization"].to_str().unwrap();
    let body = format!("{}{auth}", "x".repeat(495));
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

#[tokio::test]
async fn http_logs_and_errors_never_contain_header_or_path_credentials() {
    let log = CapturedLog::install();
    let app = axum::Router::new()
        .route("/s/pathcanary-fake/mcp", post(leaky_endpoint))
        .route("/fail", post(failing_endpoint));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let headers = BTreeMap::from([(
        "Authorization".to_owned(),
        "Bearer hdrcanary-fake-token".to_owned(),
    )]);

    let config = http_config(
        "leaky-http",
        &format!("http://{addr}/s/pathcanary-fake/mcp"),
        headers.clone(),
    );
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .unwrap();
    let logged = eventually(Duration::from_secs(10), || {
        log.text().contains("mcp server log server=leaky-http")
    })
    .await;
    assert!(logged, "notification was not logged: {}", log.text());
    client.close().await;

    let manager = McpManager::new();
    manager
        .upsert_server(http_config(
            "failing",
            &format!("http://{addr}/fail"),
            headers,
        ))
        .await;
    let error = manager.connect("failing").await.unwrap_err().to_string();
    assert!(error.contains("500"), "{error}");
    assert!(!error.contains("hdrcanary"), "{error}");

    let text = log.text();
    for canary in ["hdrcanary", "pathcanary"] {
        assert!(!text.contains(canary), "leaked {canary}: {text}");
    }
    let longest = text
        .lines()
        .filter(|line| line.contains("mcp server log"))
        .map(str::len)
        .max();
    assert!(longest < Some(2048), "notification preview is unbounded");
    server.abort();
}

#[tokio::test]
async fn connect_refuses_a_masked_credential() {
    let fx = StdioFixture::new();
    let stdio = fx.config("masked", &["--api-key", "[REDACTED:5]"]);
    let McpTransport::Stdio { args, .. } = &stdio.transport else {
        unreachable!()
    };
    assert_eq!(args[5], "[REDACTED:5]");
    let http = http_config(
        "masked",
        "https://h.example/s/[REDACTED]/mcp",
        BTreeMap::new(),
    );
    for config in [stdio, http] {
        let error = McpClient::connect(&config, ClientOptions::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing from the keychain"), "{error}");
    }
}
