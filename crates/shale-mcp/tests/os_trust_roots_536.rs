//! Regression test for issue #536: MCP HTTP clients trust CAs from the platform
//! certificate store, not only the Mozilla roots compiled into the binary.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use serde_json::json;
#[cfg(unix)]
use shale_core::mcp::{McpServerConfig, McpTransport};
use shale_mcp::http::HttpTransport;
#[cfg(unix)]
use shale_mcp::{ClientOptions, McpClient, McpError};
use shale_mcp::{TRANSPORT_EVENT_QUEUE_CAP, Transport, transport_event_channel};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::server::TlsStream;

const REPLY: &str = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
/// Prefix that [`probe`] puts on a failed request.
const REJECTED: &str = "request failed: ";

/// Set in the re-executed test process that performs the HTTPS request.
const PROBE_URL_ENV: &str = "SHALE_TEST_TRUST_ROOT_PROBE_URL";

/// Like [`PROBE_URL_ENV`], for the probe that starts with an unreadable store.
#[cfg(unix)]
const BLOCKED_PROBE_URL_ENV: &str = "SHALE_TEST_BLOCKED_STORE_PROBE_URL";
#[cfg(unix)]
const PROBE_CA_ENV: &str = "SHALE_TEST_BLOCKED_STORE_CA";

struct PrivateCaServer {
    base_url: String,
    ca_pem: String,
    /// Failed TLS handshakes. The client's error omits the certificate reason,
    /// so the test checks the alert that the server received.
    handshake_errors: Arc<Mutex<Vec<String>>>,
}

/// Serves `body` over HTTPS on loopback with a certificate from a fresh CA.
async fn serve_with_private_ca(body: &'static str) -> PrivateCaServer {
    let ca_key = KeyPair::generate().expect("CA key");
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_pem = ca_params.self_signed(&ca_key).expect("CA").pem();
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let leaf_key = KeyPair::generate().expect("leaf key");
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .expect("leaf params")
        .signed_by(&leaf_key, &issuer)
        .expect("leaf");
    let private_key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
    // The feature-selected default provider is ring, the one reqwest uses too.
    #[allow(deprecated)]
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], private_key.into())
        .expect("server certificate");
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let handshake_errors = Arc::new(Mutex::new(Vec::new()));
    let recorded_errors = Arc::clone(&handshake_errors);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            match acceptor.accept(socket).await {
                Ok(stream) => answer(stream, body).await,
                Err(err) => recorded_errors
                    .lock()
                    .expect("handshake log")
                    .push(err.to_string()),
            }
        }
    });
    PrivateCaServer {
        base_url: format!("https://127.0.0.1:{port}"),
        ca_pem,
        handshake_errors,
    }
}

/// Reads one request, body included, and replies with JSON.
async fn answer(stream: TlsStream<TcpStream>, body: &str) {
    let mut stream = BufReader::new(stream);
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().expect("content length");
        }
    }
    let mut request_body = vec![0; content_length];
    let _ = stream.read_exact(&mut request_body).await;
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Runs [`probe`] in a child process so that `SSL_CERT_FILE`, which stands in
/// for the OS certificate store, never leaks into other tests.
async fn run_probe(server: &PrivateCaServer, trusted_ca: Option<&Path>) -> (bool, String) {
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    child
        .args(["--exact", "probe", "--nocapture"])
        .env(PROBE_URL_ENV, &server.base_url)
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR");
    if let Some(path) = trusted_ca {
        child.env("SSL_CERT_FILE", path);
    }
    let output = child.output().await.expect("run probe");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn private_ca_is_accepted_only_when_the_certificate_store_trusts_it() {
    let server = serve_with_private_ca(REPLY).await;
    let directory = tempfile::tempdir().expect("tempdir");
    let ca_path = directory.path().join("ca.pem");
    std::fs::write(&ca_path, &server.ca_pem).expect("write CA");

    let (trusted, output) = run_probe(&server, Some(&ca_path)).await;
    assert!(trusted, "a CA in the store must be trusted:\n{output}");

    let (untrusted, output) = run_probe(&server, None).await;
    assert!(!untrusted, "an unknown CA must be rejected:\n{output}");
    assert!(output.contains(REJECTED), "wrong failure:\n{output}");
    let alerts = server.handshake_errors.lock().expect("handshake log");
    assert!(
        alerts.iter().any(|alert| alert.contains("UnknownCA")),
        "the client must reject the certificate itself: {alerts:?}"
    );
}

/// Child-process body; does nothing in a normal test run.
#[tokio::test]
async fn probe() {
    let Ok(base_url) = std::env::var(PROBE_URL_ENV) else {
        return;
    };
    let (events, _events_rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new(&format!("{base_url}/mcp"), &BTreeMap::new(), events)
        .expect("transport");
    if let Err(err) = transport.request(1, "initialize", Some(json!({}))).await {
        panic!("{REJECTED}{err:?}");
    }
}

/// Runs `probe_name` with a named pipe as the certificate store. Reading it
/// blocks until the probe writes the CA, so a read on the probe's only async
/// thread hangs, and the time limit reports it.
#[cfg(unix)]
async fn run_probe_with_blocked_store(probe_name: &str, envs: &[(&str, &str)]) {
    let directory = tempfile::tempdir().expect("tempdir");
    let store = directory.path().join("store.pem");
    let made = std::process::Command::new("mkfifo").arg(&store).status();
    assert!(made.expect("run mkfifo").success());
    let mut child = tokio::process::Command::new(std::env::current_exe().expect("test binary"));
    child
        .args(["--exact", probe_name, "--nocapture"])
        .envs(envs.iter().copied())
        .env("SSL_CERT_FILE", &store)
        .env_remove("SSL_CERT_DIR")
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), child.output())
        .await
        .expect("the certificate store was read on the async worker")
        .expect("run probe");
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn connecting_does_not_read_the_certificate_store_on_the_async_worker() {
    let server = serve_with_private_ca(REPLY).await;
    run_probe_with_blocked_store(
        "blocked_store_probe",
        &[
            (BLOCKED_PROBE_URL_ENV, &server.base_url),
            (PROBE_CA_ENV, &server.ca_pem),
        ],
    )
    .await;
    let alerts = server.handshake_errors.lock().expect("handshake log");
    assert!(alerts.is_empty(), "the CA must be trusted: {alerts:?}");
}

/// Child-process body; does nothing in a normal test run.
#[cfg(unix)]
#[tokio::test]
async fn blocked_store_probe() {
    let Ok(base_url) = std::env::var(BLOCKED_PROBE_URL_ENV) else {
        return;
    };
    let config = McpServerConfig {
        id: "probe".to_owned(),
        name: "Probe".to_owned(),
        transport: McpTransport::Http {
            url: format!("{base_url}/mcp"),
            headers: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    };
    let connecting =
        tokio::spawn(async move { McpClient::connect(&config, ClientOptions::default()).await });
    // Reached only if `connect` gives this thread back while the read waits.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!connecting.is_finished());
    let store = std::env::var_os("SSL_CERT_FILE").expect("store path");
    std::fs::write(store, std::env::var(PROBE_CA_ENV).expect("CA")).expect("write CA");
    // The canned reply is no valid handshake. Only a transport failure matters.
    if let Err(err @ McpError::Http(_)) = connecting.await.expect("connect task") {
        panic!("{REJECTED}{err:?}");
    }
}
