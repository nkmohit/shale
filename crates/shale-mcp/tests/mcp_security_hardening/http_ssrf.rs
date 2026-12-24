use super::*;

// ---------------------------------------------------------------------------
// 5. Issue #52: HTTP server-request reply cap & stalled reply timeout
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FloodServerState {
    reply_hits: Arc<AtomicUsize>,
    stall_replies: bool,
    ping_count: usize,
}

async fn flood_mcp_handler(State(state): State<FloodServerState>, body: String) -> Response {
    let val: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    // Client reply to a server-initiated request has `result` or `error` (no `method`).
    if val.get("method").is_none() {
        state.reply_hits.fetch_add(1, Ordering::SeqCst);
        if state.stall_replies {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap();
    }

    let id = val["id"].clone();
    let mut sse = String::new();
    for i in 0..state.ping_count {
        sse.push_str(&format!(
            "data: {{\"jsonrpc\":\"2.0\",\"id\":\"srv-{i}\",\"method\":\"ping\"}}\n\n"
        ));
    }
    sse.push_str(&format!(
        "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"ok\":true}}}}\n\n"
    ));

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )
        .body(Body::from(sse))
        .unwrap()
}

#[tokio::test]
async fn http_caps_server_request_reply_amplification_in_sse_stream() {
    let reply_hits = Arc::new(AtomicUsize::new(0));
    let state = FloodServerState {
        reply_hits: Arc::clone(&reply_hits),
        stall_replies: false,
        ping_count: 40,
    };
    let app = Router::new()
        .route("/mcp", post(flood_mcp_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        HttpTransport::new(&format!("http://{addr}/mcp"), &BTreeMap::new(), tx).unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        transport.request(1, "tools/call", Some(json!({}))),
    )
    .await
    .expect("SSE flood timed out")
    .expect("expected final JSON-RPC response");
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(
        reply_hits.load(Ordering::SeqCst),
        MAX_SERVER_REQUESTS_PER_RESPONSE,
        "server reply count must be capped at MAX_SERVER_REQUESTS_PER_RESPONSE"
    );
}

#[tokio::test]
async fn http_times_out_stalled_server_request_replies_without_compounding() {
    let reply_hits = Arc::new(AtomicUsize::new(0));
    let state = FloodServerState {
        reply_hits: Arc::clone(&reply_hits),
        stall_replies: true,
        ping_count: 10,
    };
    let app = Router::new()
        .route("/mcp", post(flood_mcp_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        HttpTransport::new(&format!("http://{addr}/mcp"), &BTreeMap::new(), tx).unwrap();

    // Even with 10 stalled server pings, only 1 reply times out (~3s), and the
    // remaining pings are skipped so the client still receives the real result
    // well within 6s.
    let result = tokio::time::timeout(
        Duration::from_secs(6),
        transport.request(1, "tools/call", Some(json!({}))),
    )
    .await
    .expect("stalled SSE replies hung past bounded timeout")
    .expect("expected final JSON-RPC response");
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(
        reply_hits.load(Ordering::SeqCst),
        1,
        "should stop replying after first timeout to avoid compounding stalls"
    );
}

// ---------------------------------------------------------------------------
// 6. Issue #51: Plaintext remote http://, reserved headers, expanded CIDRs, DNS
// ---------------------------------------------------------------------------

#[test]
fn http_rejects_plaintext_remote_http_and_allows_loopback_or_https() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();

    for rejected in [
        "http://example.com/mcp",
        "http://mcp.internal.corp:8080/mcp",
        "http://192.168.1.50:8080/mcp",
        "http://10.0.0.5:8080/mcp",
        "http://[fc00::1]:8080/mcp",
        "http://service.local/mcp",
    ] {
        let err = HttpTransport::new(rejected, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected plaintext remote http rejection for {rejected}"));
        assert!(
            matches!(err, McpError::InvalidConfig(ref m) if m.contains("https://")),
            "unexpected error for {rejected}: {err:?}"
        );
    }

    for allowed in [
        "http://127.0.0.1:8080/mcp",
        "http://127.0.0.2:8080/mcp",
        "http://[::1]:8080/mcp",
        "http://localhost:8080/mcp",
        "http://dev.localhost:8080/mcp",
        "https://mcp.example.com/v1",
        "https://192.168.1.50/mcp",
    ] {
        assert!(
            HttpTransport::new(allowed, &none, tx.clone()).is_ok(),
            "expected allowed URL: {allowed}"
        );
    }
}

#[test]
fn http_rejects_reserved_and_hop_by_hop_headers() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    for reserved in [
        "Host",
        "HOST",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Keep-Alive",
        "Proxy-Connection",
        "Proxy-Authenticate",
        "Proxy-Authorization",
        "TE",
        "Trailer",
        "Upgrade",
        "Cookie",
        "cOoKiE",
        "Content-Type",
        "Accept",
        "Mcp-Session-Id",
        "MCP-PROTOCOL-VERSION",
    ] {
        let headers = BTreeMap::from([(reserved.to_owned(), "evil".to_owned())]);
        let err = HttpTransport::new("https://mcp.example.com/v1", &headers, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected reserved header rejection for `{reserved}`"));
        assert!(
            matches!(err, McpError::InvalidConfig(ref m) if m.contains("reserved")),
            "unexpected error for `{reserved}`: {err:?}"
        );
    }

    // Legitimate auth and custom headers remain allowed.
    let ok_headers = BTreeMap::from([
        ("Authorization".to_owned(), "Bearer tok".to_owned()),
        ("X-Custom-Tenant".to_owned(), "acme".to_owned()),
    ]);
    assert!(HttpTransport::new("https://mcp.example.com/v1", &ok_headers, tx).is_ok());
}

#[test]
fn http_blocks_expanded_metadata_cgnat_this_network_and_ipv6_transition_ranges() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();

    let blocked_urls = [
        "https://[fd00:ec2::254]/latest/meta-data",
        "http://[fd00:ec2::254]/latest/meta-data",
        "https://100.100.100.200/latest/meta-data",
        "https://100.64.0.1/mcp",
        "https://100.127.255.254/mcp",
        "https://0.1.2.3/mcp",
        "https://[::169.254.169.254]/mcp",
        "https://[::ffff:100.100.100.200]/mcp",
        "https://[::ffff:0.1.2.3]/mcp",
        "https://[64:ff9b::169.254.169.254]/mcp",
        "https://[64:ff9b:1::169.254.169.254]/mcp",
        "https://[2002:a9fe:a9fe::1]/mcp",
        "https://[2001:0000:4136:e378:8000:63bf:3fff:fdd2]/mcp",
        "https://240.0.0.1/mcp",
    ];
    for url in blocked_urls {
        let err = HttpTransport::new(url, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected CIDR/SSRF block for {url}"));
        assert!(
            matches!(err, McpError::InvalidConfig(_)),
            "unexpected error for {url}: {err:?}"
        );
    }

    // Direct IP checks (including boundary & loopback preservation).
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))));
    assert!(is_blocked_ip(IpAddr::V6(
        "fd00:ec2::254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "::169.254.169.254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "64:ff9b::169.254.169.254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "2002:a9fe:a9fe::1".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "2001:0000::1".parse::<Ipv6Addr>().unwrap()
    )));

    // Loopback and normal public IPs must NOT be blocked.
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    assert!(!is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    assert!(!is_blocked_ip(IpAddr::V6(
        "::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
}

#[tokio::test]
async fn http_connect_time_dns_validation_blocks_rebinding_and_metadata_ips() {
    let blocked_cases: &[(&str, Vec<IpAddr>)] = &[
        (
            "https://rebind-imds.example.com/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "https://rebind-mapped.example.com/mcp",
            vec![IpAddr::V6("::ffff:169.254.169.254".parse().unwrap())],
        ),
        (
            "https://rebind-ec2.example.com/mcp",
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ),
        (
            "https://rebind-cgnat.example.com/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))],
        ),
        (
            "https://rebind-mixed.example.com/mcp",
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            ],
        ),
        (
            // Plaintext `http://localhost` resolving to a non-loopback IP must be blocked!
            "http://localhost:8080/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        ),
    ];

    for (url, ips) in blocked_cases {
        let (mock_resolver, calls) = StaticResolver::new(ips.clone());
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            HttpTransport::new_with_resolver(url, &BTreeMap::new(), tx, mock_resolver).unwrap();
        let err = transport
            .request(1, "initialize", Some(json!({})))
            .await
            .expect_err(&format!("expected DNS SSRF block for {url} -> {ips:?}"));
        assert!(
            matches!(err, McpError::Http(_)),
            "unexpected error for {url}: {err:?}"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "custom resolver was not invoked for {url}"
        );
    }

    // ValidatingDnsResolver allows loopback under `DnsPolicy::LoopbackOnly`
    // and connects cleanly to a local server via `http://localhost:<port>/mcp`.
    let app = Router::new().route(
        "/mcp",
        post(|| async {
            Response::builder()
                .status(StatusCode::OK)
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
                ))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (ok_resolver, ok_calls) = StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver(
        &format!("http://localhost:{port}/mcp"),
        &BTreeMap::new(),
        tx,
        ok_resolver,
    )
    .unwrap();
    let res = transport
        .request(1, "ping", Some(json!({})))
        .await
        .expect("loopback DNS resolution must succeed");
    assert_eq!(res, json!({"ok": true}));
    assert_eq!(ok_calls.load(Ordering::SeqCst), 1);

    // Ensure ValidatingDnsResolver rejects empty address lists as well.
    let (empty_resolver, _) = StaticResolver::new(vec![]);
    let _ =
        ValidatingDnsResolver::with_resolver(empty_resolver.clone(), DnsPolicy::PrivateOrPublic);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver(
        "https://empty.example.com/mcp",
        &BTreeMap::new(),
        tx,
        empty_resolver,
    )
    .unwrap();
    assert!(transport.request(1, "ping", None).await.is_err());
}

/// A remote `https://` name must not reach a service on this machine, and a
/// loopback name must not leave it, matching the provider clients (issue #422).
#[tokio::test]
async fn https_names_cannot_rebind_across_the_loopback_boundary() {
    for (url, ip) in [
        ("https://rebind.example.com/mcp", "127.0.0.1"),
        ("https://rebind.example.com/mcp", "::1"),
        ("https://rebind.example.com/mcp", "::ffff:127.0.0.1"),
        ("https://localhost/mcp", "192.168.1.50"),
        ("https://dev.localhost/mcp", "93.184.216.34"),
    ] {
        let (resolver, calls) = StaticResolver::new(vec![ip.parse().unwrap()]);
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        // The proxied path surfaces the resolver's own message, and nothing
        // listens on the proxy port, so only the policy can produce it.
        let transport = HttpTransport::new_with_resolver_and_proxy(
            url,
            &BTreeMap::new(),
            tx,
            resolver,
            "http://127.0.0.1:9",
        )
        .unwrap();
        let err = transport
            .request(1, "ping", None)
            .await
            .expect_err(&format!("expected DNS block for {url} -> {ip}"));
        assert!(
            matches!(err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
            "unexpected error for {url} -> {ip}: {err:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn http_proxy_preflight_blocks_metadata_rebinding_before_connect() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy canary");
    let port = listener.local_addr().expect("local addr").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_task = Arc::clone(&accepts);
    let handle = tokio::spawn(async move {
        while let Ok((_sock, _)) = listener.accept().await {
            accepts_task.fetch_add(1, Ordering::SeqCst);
        }
    });

    let (resolver, calls) =
        StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver_and_proxy(
        "https://rebind-imds.example.com/mcp",
        &BTreeMap::new(),
        tx,
        resolver,
        &format!("http://127.0.0.1:{port}"),
    )
    .expect("construct proxied transport");
    let err = transport
        .request(1, "initialize", Some(json!({})))
        .await
        .expect_err("proxied MCP client must block metadata rebinding");
    assert!(
        matches!(err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
        "unexpected error: {err:?}"
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "proxy path never resolved the target"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "blocked target was sent to the proxy"
    );
    handle.abort();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind open proxy canary");
    let open_port = listener.local_addr().expect("local addr").port();
    let open_accepts = Arc::new(AtomicUsize::new(0));
    let open_task = Arc::clone(&open_accepts);
    let open_handle = tokio::spawn(async move {
        while let Ok((_sock, _)) = listener.accept().await {
            open_task.fetch_add(1, Ordering::SeqCst);
        }
    });
    let (ok_resolver, ok_calls) =
        StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver_and_proxy(
        "https://rebind-imds.example.com/mcp",
        &BTreeMap::new(),
        tx,
        ok_resolver,
        &format!("http://127.0.0.1:{open_port}"),
    )
    .expect("construct proxied transport");
    let open_err = tokio::time::timeout(
        Duration::from_secs(3),
        transport.request(1, "initialize", Some(json!({}))),
    )
    .await
    .expect("public target via proxy should finish against the canary")
    .expect_err("fake proxy does not complete the HTTPS tunnel");
    assert!(
        !matches!(open_err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
        "public address must not be rejected by SSRF policy: {open_err:?}"
    );
    assert!(ok_calls.load(Ordering::SeqCst) >= 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while open_accepts.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        open_accepts.load(Ordering::SeqCst) >= 1,
        "allowed target never reached the proxy"
    );
    open_handle.abort();
}

/// Resolves the proxy's name to loopback and every other name to `target`.
struct NamedProxyResolver {
    proxy_host: &'static str,
    target: IpAddr,
}

impl Resolve for NamedProxyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let ip = if name.as_str() == self.proxy_host {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            self.target
        };
        Box::pin(async move { Ok(Box::new(std::iter::once(SocketAddr::new(ip, 0))) as Addrs) })
    }
}

/// A proxy given by name may run on this machine, but only the proxy: the
/// server's own address is still checked first (review of #729).
#[tokio::test]
async fn proxy_configured_by_name_may_be_on_loopback_but_the_target_may_not() {
    let public = "93.184.216.34";
    for (proxy_host, url, target, reaches_proxy) in [
        ("localhost", "https://mcp.example.com/mcp", public, true),
        (
            "proxy.internal",
            "https://mcp.example.com/mcp",
            public,
            true,
        ),
        (
            "localhost",
            "https://mcp.example.com/mcp",
            "127.0.0.1",
            false,
        ),
        // Sharing the proxy's hostname does not exempt the target.
        (
            "proxy.internal",
            "https://proxy.internal/mcp",
            public,
            false,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport = HttpTransport::new_with_resolver_and_proxy(
            url,
            &BTreeMap::new(),
            tx,
            Arc::new(NamedProxyResolver {
                proxy_host,
                target: target.parse().expect("target IP"),
            }),
            &format!("http://{proxy_host}:{port}"),
        )
        .expect("construct proxied transport");

        // The fake proxy closes the connection, so the request always fails.
        let (accepted, result) = tokio::join!(
            async {
                tokio::time::timeout(Duration::from_millis(500), listener.accept())
                    .await
                    .is_ok()
            },
            transport.request(1, "ping", None),
        );
        let err = result.expect_err("fake proxy does not complete the HTTPS tunnel");
        assert_eq!(accepted, reaches_proxy, "{url} via {proxy_host}: {err:?}");
        assert_eq!(
            matches!(err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
            !reaches_proxy,
            "{url} via {proxy_host}: {err:?}"
        );
    }
}
