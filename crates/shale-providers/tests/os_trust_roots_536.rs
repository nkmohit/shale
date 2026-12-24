//! Regression test for issue #536: provider clients trust CAs from the platform
//! certificate store, not only the Mozilla roots compiled into the binary.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use shale_core::provider::{ProviderConfig, ProviderKind};
use shale_providers::{LlmProvider, OpenAiProvider};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::server::TlsStream;

const REPLY: &str = r#"{"object":"list","data":[{"id":"gateway-model","object":"model"}]}"#;
/// Prefix that [`probe`] puts on a failed request.
const REJECTED: &str = "request failed: ";

/// Set in the re-executed test process that performs the HTTPS request.
const PROBE_URL_ENV: &str = "SHALE_TEST_TRUST_ROOT_PROBE_URL";

/// Set in the re-executed test process that starts with an unreadable store.
#[cfg(unix)]
const BLOCKED_PROBE_ENV: &str = "SHALE_TEST_BLOCKED_STORE_PROBE";

struct PrivateCaServer {
    base_url: String,
    ca_pem: String,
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
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            // A client that rejects the certificate fails here.
            if let Ok(stream) = acceptor.accept(socket).await {
                answer(stream, body).await;
            }
        }
    });
    PrivateCaServer {
        base_url: format!("https://127.0.0.1:{port}"),
        ca_pem,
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
    assert!(
        output.contains(REJECTED) && output.contains("UnknownIssuer"),
        "wrong failure:\n{output}"
    );
}

/// Child-process body; does nothing in a normal test run.
#[tokio::test]
async fn probe() {
    let Ok(base_url) = std::env::var(PROBE_URL_ENV) else {
        return;
    };
    let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    config.base_url = format!("{base_url}/v1");
    let provider = OpenAiProvider::new(&config, None).expect("provider");
    match provider.list_models().await {
        Ok(models) => assert_eq!(models.len(), 1),
        Err(err) => panic!("{REJECTED}{err:?}"),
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
async fn the_certificate_store_is_never_read_on_the_async_worker() {
    run_probe_with_blocked_store(
        "blocked_store_probe",
        // Nothing listens on this proxy, so the probe never leaves the machine.
        &[
            (BLOCKED_PROBE_ENV, "1"),
            ("HTTPS_PROXY", "http://127.0.0.1:1"),
            ("NO_PROXY", ""),
        ],
    )
    .await;
}

/// Child-process body; does nothing in a normal test run.
#[cfg(unix)]
#[tokio::test]
async fn blocked_store_probe() {
    if std::env::var_os(BLOCKED_PROBE_ENV).is_none() {
        return;
    }
    // Runs at every start. It must not touch the store at all: nothing has been
    // written to the pipe yet, so a read would hang here.
    let probe = "http://127.0.0.1:1";
    let report =
        shale_providers::detect_local_servers_at(probe, probe, Duration::from_millis(200)).await;
    assert_eq!(report.online_servers().count(), 0);

    let fetching = tokio::spawn(shale_providers::fetch_url_context("https://93.184.216.34/"));
    // Reached only if the fetch gives this thread back while the read waits.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!fetching.is_finished());
    std::fs::write(std::env::var_os("SSL_CERT_FILE").expect("store path"), "").expect("write");
    let fetched = fetching.await.expect("fetch task");
    assert!(fetched.is_err(), "the proxy is unreachable: {fetched:?}");
}
