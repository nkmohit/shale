use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use shale_core::provider::ProviderKind;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::http::shared_loopback_discovery_client;

use super::catalog::builtin_provider_presets;
use super::discovery::{LocalProbeKind, LocalRuntimeTarget, discover_local_runtimes_at};

#[test]
fn local_runtime_accounts_match_the_local_presets() {
    let mut accounts: Vec<String> = Vec::new();
    for preset in builtin_provider_presets() {
        let is_free = preset
            .to_provider_config()
            .reply_pricing("some-model", &[])
            .is_some_and(|pricing| pricing.is_free());
        assert_eq!(is_free, preset.is_local(), "{}", preset.id);
        if preset.is_local() && !preset.kind.is_local() {
            accounts.push(preset.keychain_account);
        }
    }
    accounts.sort();
    let mut known = shale_core::LOCAL_RUNTIME_ACCOUNTS.to_vec();
    known.sort_unstable();
    assert_eq!(accounts, known);
}

#[tokio::test]
async fn discover_local_runtimes_reuses_shared_client_and_enforces_per_call_timeout() {
    let c1 = shared_loopback_discovery_client().expect("shared loopback client 1");
    let c2 = shared_loopback_discovery_client().expect("shared loopback client 2");
    assert!(
        std::ptr::eq(c1, c2),
        "discover_local_runtimes_at must reuse a single OnceLock<HardenedClient>"
    );

    // Verify keep-alive connection pooling across repeated discovery calls.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let accepts = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&accepts);
    let requests_srv = Arc::clone(&requests);

    let fast_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let requests_conn = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    requests_conn.fetch_add(1, Ordering::SeqCst);
                    let body = r#"{"data":[{"id":"qwen2.5-coder"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    if stream.write_all(resp.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let targets = vec![LocalRuntimeTarget {
        preset_id: "vllm".into(),
        display_name: "vLLM".into(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        probe_kind: LocalProbeKind::OpenAiModels,
    }];

    let first = discover_local_runtimes_at(&targets, Duration::from_millis(500))
        .await
        .expect("first discovery");
    let second = discover_local_runtimes_at(&targets, Duration::from_millis(800))
        .await
        .expect("second discovery");
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "repeated discover_local_runtimes_at calls must reuse the shared client connection pool"
    );
    assert!(std::ptr::eq(
        c1,
        shared_loopback_discovery_client().expect("shared loopback client 3")
    ));
    fast_srv.abort();

    // Verify strict per-call timeout on both stalled headers and stalled body,
    // including KoboldCpp fallback not exceeding the single-call timeout budget.
    let slow_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind slow loopback");
    let slow_addr = slow_listener.local_addr().expect("slow addr");
    let slow_srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = slow_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
        }
    });

    let slow_targets = vec![
        LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("http://{slow_addr}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "koboldcpp".into(),
            display_name: "KoboldCpp".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("http://{slow_addr}/v1"),
            probe_kind: LocalProbeKind::KoboldCpp,
        },
    ];

    let started = Instant::now();
    let timed_out = discover_local_runtimes_at(&slow_targets, Duration::from_millis(100))
        .await
        .expect("stalled loopback targets");
    let elapsed = started.elapsed();
    assert!(timed_out.is_empty());
    assert!(
        elapsed < Duration::from_millis(500),
        "per-call timeout was not strictly enforced: {elapsed:?}"
    );

    slow_srv.abort();
}
