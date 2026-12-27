//! End-to-end TLS wire tests for Azure OpenAI authentication and `api-version`
//! query handling (issue #963).
//!
//! Runs against a local `rustls` server reached via a loopback HTTP `CONNECT`
//! proxy, trusting the ephemeral test CA only inside a re-executed child
//! process (mirroring `os_trust_roots_536.rs`) so `SSL_CERT_FILE` never leaks
//! into other tests.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use shale_providers::{LlmProvider, OpenAiProvider, azure_openai_base_url};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::server::TlsStream;

use super::*;

const PROXY_ENV: &str = "SHALE_TEST_AZURE_PROXY_URL";
const DEFAULT_API_VERSION: &str = "2024-10-21";

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
}

struct PublicIpResolver;

impl Resolve for PublicIpResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 0);
        Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as Addrs) })
    }
}

async fn spawn_azure_tls_and_proxy() -> (String, String, Arc<Mutex<Vec<RecordedRequest>>>) {
    let ca_key = KeyPair::generate().expect("CA key");
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_pem = ca_params.self_signed(&ca_key).expect("CA").pem();
    let issuer = Issuer::from_params(&ca_params, &ca_key);

    let leaf_key = KeyPair::generate().expect("leaf key");
    let leaf = CertificateParams::new(vec![
        "contoso.openai.azure.com".to_owned(),
        "contoso.cognitiveservices.azure.com".to_owned(),
        "fakeopenai.azure.com.evil.example".to_owned(),
    ])
    .expect("leaf params")
    .signed_by(&leaf_key, &issuer)
    .expect("leaf cert");
    let private_key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
    #[allow(deprecated)]
    let tls_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], private_key.into())
        .expect("server tls config");
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

    let tls_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls");
    let tls_addr = tls_listener.local_addr().expect("tls local addr");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_srv = Arc::clone(&recorded);

    tokio::spawn(async move {
        while let Ok((socket, _)) = tls_listener.accept().await {
            let acceptor = acceptor.clone();
            let recorded = Arc::clone(&recorded_srv);
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(socket).await {
                    handle_tls_request(stream, recorded).await;
                }
            });
        }
    });

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy_addr = proxy_listener.local_addr().expect("proxy local addr");
    tokio::spawn(async move {
        while let Ok((socket, _)) = proxy_listener.accept().await {
            tokio::spawn(async move {
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if line == "\r\n" {
                        break;
                    }
                    line.clear();
                }
                let mut client_stream = reader.into_inner();
                let Ok(mut upstream) = TcpStream::connect(tls_addr).await else {
                    return;
                };
                if client_stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client_stream, &mut upstream).await;
            });
        }
    });

    (format!("http://{proxy_addr}"), ca_pem, recorded)
}

async fn handle_tls_request(
    stream: TlsStream<TcpStream>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(lower, val);
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body).await;

    let is_auth_error = headers
        .get("api-key")
        .is_some_and(|v| v == "bad-canary-key-963");
    let echo_key = headers.get("api-key").cloned().unwrap_or_default();
    recorded.lock().await.push(RecordedRequest {
        method: method.clone(),
        target: target.clone(),
        headers,
    });

    let mut stream = reader.into_inner();
    let reply = if is_auth_error {
        let payload = json!({
            "error": {
                "code": "401",
                "message": format!("Access denied for api-key: {echo_key} and Api-Key: extra-secret-963")
            }
        })
        .to_string();
        format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else if method == "GET" {
        let payload = r#"{"object":"list","data":[{"id":"gpt-4o","object":"model"}]}"#;
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        let sse = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
            sse.len()
        )
    };
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn make_provider(base_url: String, secret: &str, proxy_url: &str) -> OpenAiProvider {
    OpenAiProvider::new_with_resolver_and_proxy(
        &provider_cfg(ProviderKind::OpenAiCompatible, base_url),
        Some(SecretKey::new(secret)),
        Arc::new(PublicIpResolver),
        proxy_url,
    )
    .expect("build proxied provider")
}

async fn send_hi(provider: &OpenAiProvider) -> Result<String, ProviderError> {
    let req = ChatRequest::new(
        "gpt-4o",
        vec![sample_user_msg("hi")],
        ModelParams::default(),
    );
    let mut stream = provider.stream_chat(req, CancellationToken::new()).await?;
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(chunk) = part? {
            text.push_str(&chunk);
        }
    }
    Ok(text)
}

#[tokio::test(flavor = "multi_thread")]
async fn azure_openai_wire_auth_api_version_and_redaction() {
    let (proxy_url, ca_pem, recorded) = spawn_azure_tls_and_proxy().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let ca_path = dir.path().join("azure-test-ca.pem");
    std::fs::write(&ca_path, &ca_pem).expect("write test CA");

    let output = tokio::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "azure::azure_probe", "--nocapture"])
        .env(PROXY_ENV, &proxy_url)
        .env("SSL_CERT_FILE", &ca_path)
        .env_remove("SSL_CERT_DIR")
        .output()
        .await
        .expect("run azure_probe");
    assert!(
        output.status.success(),
        "azure_probe failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let reqs = recorded.lock().await;
    assert_eq!(reqs.len(), 8, "unexpected request count: {reqs:#?}");

    // 1. Deployment URL built by azure_openai_base_url appends default api-version and sends api-key.
    let r = &reqs[0];
    assert_eq!(r.method, "POST");
    assert_eq!(
        r.target,
        format!("/openai/deployments/gpt-4o/chat/completions?api-version={DEFAULT_API_VERSION}")
    );
    assert_eq!(
        r.headers.get("api-key").map(String::as_str),
        Some("azure-dep-key-963")
    );
    assert!(!r.headers.contains_key("authorization"));

    // 2. list_models on deployment URL also sends api-key and default api-version.
    let r = &reqs[1];
    assert_eq!(r.method, "GET");
    assert_eq!(
        r.target,
        format!("/openai/deployments/gpt-4o/models?api-version={DEFAULT_API_VERSION}")
    );
    assert_eq!(
        r.headers.get("api-key").map(String::as_str),
        Some("azure-dep-key-963")
    );
    assert!(!r.headers.contains_key("authorization"));

    // 3. Custom api-version in base_url is preserved cleanly without duplication or broken join.
    let r = &reqs[2];
    assert_eq!(
        r.target,
        "/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview"
    );
    assert_eq!(
        r.headers.get("api-key").map(String::as_str),
        Some("azure-custom-key-963")
    );
    assert!(!r.headers.contains_key("authorization"));

    // 4. Azure /openai/v1 sends api-key without forcing deployment api-version.
    let r = &reqs[3];
    assert_eq!(r.target, "/openai/v1/chat/completions");
    assert_eq!(
        r.headers.get("api-key").map(String::as_str),
        Some("azure-v1-key-963")
    );
    assert!(!r.headers.contains_key("authorization"));

    // 5. cognitiveservices.azure.com with Entra JWT sends Authorization: Bearer <jwt>, no api-key.
    let jwt =
        "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJodHRwczovL2NvZ25pdGl2ZXNlcnZpY2VzLmF6dXJlLmNvbSJ9.sig";
    let r = &reqs[4];
    assert_eq!(
        r.target,
        format!("/openai/deployments/gpt-4o/chat/completions?api-version={DEFAULT_API_VERSION}")
    );
    assert_eq!(
        r.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {jwt}").as_str())
    );
    assert!(!r.headers.contains_key("api-key"));

    // 6. Explicit Bearer-prefixed token sends single Authorization: Bearer prefix, no api-key.
    let r = &reqs[5];
    assert_eq!(
        r.headers.get("authorization").map(String::as_str),
        Some("Bearer explicit-entra-token")
    );
    assert!(!r.headers.contains_key("api-key"));

    // 7. Spoofed host keeps standard Authorization: Bearer and no Azure handling.
    let r = &reqs[6];
    assert_eq!(r.target, "/v1/chat/completions");
    assert_eq!(
        r.headers.get("authorization").map(String::as_str),
        Some("Bearer non-azure-key")
    );
    assert!(!r.headers.contains_key("api-key"));

    // 8. 401 failure request used bad-canary-key-963 in api-key header (redaction verified in probe).
    let r = &reqs[7];
    assert_eq!(
        r.headers.get("api-key").map(String::as_str),
        Some("bad-canary-key-963")
    );
}

/// Child-process body; no-op during normal test runs without `PROXY_ENV`.
#[tokio::test]
async fn azure_probe() {
    let Ok(proxy_url) = std::env::var(PROXY_ENV) else {
        return;
    };

    // 1 & 2: Deployment URL from azure_openai_base_url (chat + list_models).
    let dep_url = azure_openai_base_url("contoso", Some("gpt-4o")).expect("azure deploy url");
    let dep = make_provider(dep_url.clone(), "azure-dep-key-963", &proxy_url);
    assert!(!format!("{dep:?}").contains("azure-dep-key-963"));
    assert_eq!(send_hi(&dep).await.expect("dep chat"), "ok");
    assert_eq!(dep.list_models().await.expect("dep models").len(), 1);

    // 3: Deployment URL with custom api-version query parameter.
    let custom = make_provider(
        "https://contoso.openai.azure.com/openai/deployments/gpt-4o/?api-version=2025-01-01-preview"
            .to_owned(),
        "azure-custom-key-963",
        &proxy_url,
    );
    assert_eq!(send_hi(&custom).await.expect("custom chat"), "ok");

    // 4: Azure /openai/v1 endpoint.
    let v1_url = azure_openai_base_url("contoso", None).expect("azure v1 url");
    let v1 = make_provider(v1_url, "azure-v1-key-963", &proxy_url);
    assert_eq!(send_hi(&v1).await.expect("v1 chat"), "ok");

    // 5: cognitiveservices.azure.com with Entra ID JWT.
    let jwt =
        "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJodHRwczovL2NvZ25pdGl2ZXNlcnZpY2VzLmF6dXJlLmNvbSJ9.sig";
    let cog = make_provider(
        "https://contoso.cognitiveservices.azure.com/openai/deployments/gpt-4o".to_owned(),
        jwt,
        &proxy_url,
    );
    assert_eq!(send_hi(&cog).await.expect("jwt chat"), "ok");

    // 6: Explicit Bearer prefix.
    let bearer = make_provider(dep_url.clone(), "Bearer explicit-entra-token", &proxy_url);
    assert_eq!(send_hi(&bearer).await.expect("bearer chat"), "ok");

    // 7: Spoofed host.
    let spoof = make_provider(
        "https://fakeopenai.azure.com.evil.example/v1".to_owned(),
        "non-azure-key",
        &proxy_url,
    );
    assert_eq!(send_hi(&spoof).await.expect("spoof chat"), "ok");

    // 8: HTTP 401 echoing api-key values must redact both secrets.
    let bad = make_provider(dep_url, "bad-canary-key-963", &proxy_url);
    let err = send_hi(&bad).await.expect_err("expected 401");
    assert!(matches!(err, ProviderError::Auth { .. }), "got {err:?}");
    let display = err.to_string();
    let debug = format!("{err:?}");
    for leaked in ["bad-canary-key-963", "extra-secret-963"] {
        assert!(
            !display.contains(leaked),
            "Display leaked {leaked}: {display}"
        );
        assert!(!debug.contains(leaked), "Debug leaked {leaked}: {debug}");
    }
}
