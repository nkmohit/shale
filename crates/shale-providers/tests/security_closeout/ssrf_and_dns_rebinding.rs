use super::*;

// ---------------------------------------------------------------------------
// 1. Issue #51: Expanded SSRF CIDR matrix & DnsPolicy enforcement
// ---------------------------------------------------------------------------

#[test]
fn cidr_matrix_blocks_all_metadata_cgnat_this_network_reserved_and_transition_ranges() {
    let unconditionally_blocked: &[&str] = &[
        // 0.0.0.0/8 ("this network")
        "0.0.0.0",
        "0.1.2.3",
        "0.255.255.255",
        // 100.64.0.0/10 (RFC 6598 CGNAT / Alibaba Cloud IMDS)
        "100.64.0.0",
        "100.64.0.1",
        "100.100.100.200",
        "100.127.255.254",
        // 169.254.0.0/16 (link-local / AWS, GCP, Azure IMDS)
        "169.254.0.1",
        "169.254.169.254",
        // 224.0.0.0/4 (multicast)
        "224.0.0.1",
        "239.255.255.255",
        // 240.0.0.0/4 (reserved + limited broadcast)
        "240.0.0.1",
        "255.255.255.255",
        // AWS EC2 IPv6 IMDS/DNS (fd00:ec2::/32)
        "fd00:ec2::254",
        "fd00:ec2::1",
        // IPv6 unspecified, link-local, multicast
        "::",
        "fe80::1",
        "febf::abcd",
        "ff02::1",
        // IPv4-mapped IPv6 for blocked ranges
        "::ffff:0.1.2.3",
        "::ffff:100.100.100.200",
        "::ffff:169.254.169.254",
        "::ffff:224.0.0.1",
        "::ffff:240.0.0.1",
        // Deprecated IPv4-compatible IPv6 (including ::127.0.0.1 and ::169.254.169.254)
        "::169.254.169.254",
        "::127.0.0.1",
        "::10.0.0.1",
        // NAT64 (64:ff9b::/96 and 64:ff9b:1::/48)
        "64:ff9b::169.254.169.254",
        "64:ff9b::10.0.0.1",
        "64:ff9b:1::169.254.169.254",
        // 6to4 (2002::/16)
        "2002:a9fe:a9fe::1",
        "2002:7f00:0001::1",
        // Teredo (2001:0000::/32)
        "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
        "2001::1",
    ];

    for raw in unconditionally_blocked {
        let ip: IpAddr = raw.parse().expect("valid IP literal");
        assert!(is_blocked_ip(ip), "expected is_blocked_ip({raw}) == true");
        assert!(
            !is_private_ip(ip),
            "blocked IP {raw} must never be classified as allowed private IP"
        );
        for policy in [
            DnsPolicy::PublicOnly,
            DnsPolicy::LoopbackOnly,
            DnsPolicy::LocalNetwork,
            DnsPolicy::PrivateOrPublic,
        ] {
            assert!(
                !policy.allows(ip),
                "blocked IP {raw} must be denied under {policy:?}"
            );
        }
    }

    // Loopback IPs (127.0.0.1, ::1, ::ffff:127.0.0.1) are NOT unconditionally blocked,
    // and are allowed ONLY under loopback-permitting policies.
    for raw in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
        let ip: IpAddr = raw.parse().expect("loopback IP");
        assert!(
            !is_blocked_ip(ip),
            "loopback {raw} must not be unconditionally blocked"
        );
        assert!(is_loopback_ip(ip), "expected is_loopback_ip({raw}) == true");
        assert!(!DnsPolicy::PublicOnly.allows(ip));
        assert!(!DnsPolicy::PrivateOrPublic.allows(ip));
        assert!(DnsPolicy::LoopbackOnly.allows(ip));
        assert!(DnsPolicy::LocalNetwork.allows(ip));
    }

    // Private RFC 1918 / ULA IPs are denied on PublicOnly and LoopbackOnly,
    // permitted only on LocalNetwork and PrivateOrPublic.
    for raw in [
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.5",
        "::ffff:10.0.0.1",
        "fc00::1",
        "fd12:3456::1",
    ] {
        let ip: IpAddr = raw.parse().expect("private IP");
        assert!(!is_blocked_ip(ip));
        assert!(is_private_ip(ip), "expected is_private_ip({raw}) == true");
        assert!(!DnsPolicy::PublicOnly.allows(ip));
        assert!(!DnsPolicy::LoopbackOnly.allows(ip));
        assert!(DnsPolicy::LocalNetwork.allows(ip));
        assert!(DnsPolicy::PrivateOrPublic.allows(ip));
    }

    // Globally routable public IPs (including addresses right outside 100.64.0.0/10)
    // are allowed on PublicOnly and PrivateOrPublic, denied on LoopbackOnly and LocalNetwork.
    for raw in [
        "100.63.255.255",
        "100.128.0.1",
        "93.184.216.34",
        "1.1.1.1",
        "2606:2800:220:1:248:1893:25c8:1946",
    ] {
        let ip: IpAddr = raw.parse().expect("public IP");
        assert!(!is_blocked_ip(ip), "public IP {raw} must not be blocked");
        assert!(!is_loopback_ip(ip));
        assert!(!is_private_ip(ip));
        assert!(DnsPolicy::PublicOnly.allows(ip));
        assert!(DnsPolicy::PrivateOrPublic.allows(ip));
        assert!(!DnsPolicy::LoopbackOnly.allows(ip));
        assert!(!DnsPolicy::LocalNetwork.allows(ip));
    }
}

#[test]
fn provider_and_updater_url_validation_rejects_expanded_ssrf_cidrs() {
    let blocked_https_urls = [
        "https://[fd00:ec2::254]/latest/meta-data",
        "https://100.100.100.200/latest/meta-data",
        "https://100.64.0.1/v1",
        "https://100.127.255.254/v1",
        "https://0.1.2.3/v1",
        "https://240.0.0.1/v1",
        "https://224.0.0.1/v1",
        "https://255.255.255.255/v1",
        "https://[::169.254.169.254]/v1",
        "https://[::127.0.0.1]/v1",
        "https://[::ffff:100.100.100.200]/v1",
        "https://[::ffff:0.1.2.3]/v1",
        "https://[64:ff9b::169.254.169.254]/v1",
        "https://[64:ff9b:1::169.254.169.254]/v1",
        "https://[2002:a9fe:a9fe::1]/v1",
        "https://[2001:0000:4136:e378:8000:63bf:3fff:fdd2]/v1",
    ];

    let all_kinds = [
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Google,
        ProviderKind::OpenRouter,
        ProviderKind::OpenAiCompatible,
        ProviderKind::Ollama,
        ProviderKind::LmStudio,
    ];

    for url in blocked_https_urls {
        for kind in all_kinds {
            let err = build_provider(&cfg(kind, url), Some(SecretKey::new("sk-test")))
                .err()
                .unwrap_or_else(|| panic!("expected SSRF rejection for {kind:?} -> {url}"));
            assert!(
                matches!(err, ProviderError::InvalidConfig(_)),
                "unexpected error for {kind:?} -> {url}: {err:?}"
            );
        }

        assert!(
            matches!(
                UpdateChecker::with_endpoint(url),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected UpdateChecker rejection for {url}"
        );
        assert!(
            matches!(
                validate_asset_redirect_url(url, false),
                Err(UpdateError::InvalidUrl(_))
            ),
            "expected redirect validator rejection for {url}"
        );
    }

    // Even local providers must reject plaintext http:// to AWS EC2 IPv6 IMDS and CGNAT/transition CIDRs.
    for local_kind in [ProviderKind::Ollama, ProviderKind::LmStudio] {
        for url in [
            "http://[fd00:ec2::254]/v1",
            "http://100.100.100.200/v1",
            "http://0.1.2.3/v1",
            "http://[::169.254.169.254]/v1",
            "http://[64:ff9b::169.254.169.254]/v1",
            "http://[2002:a9fe:a9fe::1]/v1",
            "http://[2001::1]/v1",
        ] {
            assert!(
                matches!(
                    build_provider(&cfg(local_kind, url), None),
                    Err(ProviderError::InvalidConfig(_))
                ),
                "local provider {local_kind:?} must block {url}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Issue #51: Connect-time DNS rebinding defense across cloud, local & updater
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cloud_providers_block_connect_time_dns_rebinding_before_socket_connect() {
    let (canary_port, accepted, canary_handle) = spawn_connection_canary().await;

    let blocked_dns_cases: &[(&str, Vec<IpAddr>)] = &[
        (
            "imds-v4",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "imds-v4-mapped",
            vec![IpAddr::V6("::ffff:169.254.169.254".parse().unwrap())],
        ),
        (
            "ec2-imds-v6",
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ),
        ("cgnat", vec![IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))]),
        ("this-network", vec![IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3))]),
        ("reserved-v4", vec![IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))]),
        (
            "nat64",
            vec![IpAddr::V6("64:ff9b::169.254.169.254".parse().unwrap())],
        ),
        (
            "6to4",
            vec![IpAddr::V6("2002:a9fe:a9fe::1".parse().unwrap())],
        ),
        ("teredo", vec![IpAddr::V6("2001::1".parse().unwrap())]),
        ("loopback-v4-canary", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        ("loopback-v6", vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]),
        (
            "loopback-v4-mapped",
            vec![IpAddr::V6("::ffff:127.0.0.1".parse().unwrap())],
        ),
        ("private-10", vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]),
        (
            "private-192",
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5))],
        ),
        ("private-ula", vec![IpAddr::V6("fc00::1".parse().unwrap())]),
        (
            "mixed-public-and-imds",
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            ],
        ),
        ("empty-dns", vec![]),
    ];

    let endpoint = format!("https://rebind.example.com:{canary_port}/v1");

    for (case_name, ips) in blocked_dns_cases {
        // Test OpenAI cloud client
        let (resolver, calls) = StaticResolver::pair(ips.clone());
        let provider = OpenAiProvider::new_with_resolver(
            &cfg(ProviderKind::OpenAi, &endpoint),
            Some(SecretKey::new("sk-rebind-test")),
            resolver,
        )
        .expect("construct OpenAI provider");
        let req = ChatRequest::new(
            "gpt-4.1",
            vec![Message::user(ConversationId::new(), None, "hi")],
            ModelParams::default(),
        );
        let err = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .err()
            .unwrap_or_else(|| panic!("OpenAI must block DNS case `{case_name}` ({ips:?})"));
        assert!(
            matches!(err, ProviderError::Network(_)),
            "expected Network error for OpenAI `{case_name}`, got {err:?}"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "resolver was not called for OpenAI `{case_name}`"
        );
    }

    // Verify Anthropic and Gemini cloud clients also enforce connect-time ValidatingDnsResolver
    // against live loopback canary and IMDS rebinding.
    for ips in [
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
    ] {
        let (ant_res, ant_calls) = StaticResolver::pair(ips.clone());
        let anthropic = AnthropicProvider::new_with_resolver(
            &cfg(ProviderKind::Anthropic, &endpoint),
            Some(SecretKey::new("sk-ant-rebind-test")),
            ant_res,
        )
        .expect("construct Anthropic provider");
        let ant_err = anthropic
            .stream_chat(
                ChatRequest::new(
                    "claude-sonnet-4-5",
                    vec![Message::user(ConversationId::new(), None, "hi")],
                    ModelParams::default(),
                ),
                CancellationToken::new(),
            )
            .await
            .err()
            .expect("Anthropic must block rebinding DNS");
        assert!(matches!(ant_err, ProviderError::Network(_)));
        assert!(ant_calls.load(Ordering::SeqCst) >= 1);

        let (gem_res, gem_calls) = StaticResolver::pair(ips.clone());
        let gemini = GeminiProvider::new_with_resolver(
            &cfg(ProviderKind::Google, &endpoint),
            Some(SecretKey::new("AIza-rebind-test")),
            gem_res,
        )
        .expect("construct Gemini provider");
        let gem_err = gemini
            .stream_chat(
                ChatRequest::new(
                    "gemini-2.5-pro",
                    vec![Message::user(ConversationId::new(), None, "hi")],
                    ModelParams::default(),
                ),
                CancellationToken::new(),
            )
            .await
            .err()
            .expect("Gemini must block rebinding DNS");
        assert!(matches!(gem_err, ProviderError::Network(_)));
        assert!(gem_calls.load(Ordering::SeqCst) >= 1);
    }

    // Confirm zero TCP sockets ever reached our local 127.0.0.1 canary listener.
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "DNS-rebinding request established a TCP connection to loopback!"
    );
    canary_handle.abort();
}

#[tokio::test]
async fn updater_blocks_connect_time_dns_rebinding_and_permits_loopback_only_for_local_endpoints() {
    let (canary_port, accepted, canary_handle) = spawn_connection_canary().await;
    let remote_url = format!("https://releases.example.com:{canary_port}/latest");

    let blocked_remote_ips: &[(&str, Vec<IpAddr>)] = &[
        (
            "imds-v4",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "imds-v4-mapped",
            vec![IpAddr::V6("::ffff:169.254.169.254".parse().unwrap())],
        ),
        (
            "ec2-imds-v6",
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ),
        ("loopback-v4", vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
        ("loopback-v6", vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]),
        ("private-10", vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]),
        ("cgnat", vec![IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))]),
        (
            "mixed-public-private",
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            ],
        ),
        ("empty", vec![]),
    ];

    for (name, ips) in blocked_remote_ips {
        let (resolver, calls) = StaticResolver::pair(ips.clone());
        let checker = UpdateChecker::with_endpoint_and_resolver(&remote_url, resolver)
            .expect("construct remote updater");
        let err = checker
            .check_latest_release("0.1.0")
            .await
            .expect_err(&format!("remote updater must block `{name}`"));
        assert!(
            matches!(err, UpdateError::Network(_)),
            "expected Network error for `{name}`, got {err:?}"
        );
        assert!(calls.load(Ordering::SeqCst) >= 1);
    }

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "remote UpdateChecker opened a socket to loopback canary!"
    );
    canary_handle.abort();

    // Local loopback mock endpoint (`http://localhost:<port>/latest`) MUST succeed
    // when DNS resolves to 127.0.0.1, and MUST fail if DNS rebinds off loopback.
    let app = Router::new().route(
        "/latest",
        get(|| async {
            axum::Json(json!({
                "tag_name": "v0.1.0",
                "html_url": "http://localhost/releases/v0.1.0",
                "draft": false,
                "prerelease": false,
                "assets": []
            }))
        }),
    );
    let mock_port = spawn_mock_listener(app).await;
    let local_url = format!("http://localhost:{mock_port}/latest");

    let (ok_res, ok_calls) = StaticResolver::pair(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let ok_checker =
        UpdateChecker::with_endpoint_and_resolver(&local_url, ok_res).expect("local checker");
    let status = ok_checker
        .check_latest_release("0.1.0")
        .await
        .expect("loopback updater should succeed");
    assert_eq!(status, UpdateStatus::UpToDate);
    assert_eq!(ok_calls.load(Ordering::SeqCst), 1);

    // Loopback endpoint rebinding to public, private, or metadata IP is blocked.
    for bad_ip in [
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
    ] {
        let (bad_res, bad_calls) = StaticResolver::pair(vec![bad_ip]);
        let checker =
            UpdateChecker::with_endpoint_and_resolver(&local_url, bad_res).expect("local checker");
        let err = checker
            .check_latest_release("0.1.0")
            .await
            .expect_err(&format!("loopback updater must reject rebind to {bad_ip}"));
        assert!(matches!(err, UpdateError::Network(_)));
        assert!(bad_calls.load(Ordering::SeqCst) >= 1);
    }
}

#[tokio::test]
async fn local_providers_preserve_loopback_and_lan_while_blocking_metadata_and_public_rebind() {
    let app = Router::new().route(
        "/api/tags",
        get(|| async {
            axum::Json(json!({
                "models": [{ "name": "llama3.3:latest" }]
            }))
        }),
    );
    let port = spawn_mock_listener(app).await;

    // 1. Ollama at `http://localhost:<port>` permits loopback 127.0.0.1
    let (ok_res, ok_calls) = StaticResolver::pair(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let ollama = OpenAiProvider::new_with_resolver(
        &cfg(ProviderKind::Ollama, format!("http://localhost:{port}")),
        None,
        ok_res,
    )
    .expect("construct local Ollama");
    assert!(
        ollama.health_check().await.expect("health check"),
        "local Ollama loopback health check should succeed"
    );
    assert!(ok_calls.load(Ordering::SeqCst) >= 1);

    // 2. Ollama at `http://localhost:<port>` rejects DNS rebinding to metadata, private, or public
    for bad_ip in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V6("fd00:ec2::254".parse().unwrap()),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
    ] {
        let (bad_res, calls) = StaticResolver::pair(vec![bad_ip]);
        let ollama = OpenAiProvider::new_with_resolver(
            &cfg(ProviderKind::Ollama, format!("http://localhost:{port}")),
            None,
            bad_res,
        )
        .expect("construct Ollama");
        // health_check maps ProviderError::Network to Ok(false)
        assert!(
            !ollama.health_check().await.expect("network maps to false"),
            "Ollama localhost must block DNS rebind to {bad_ip}"
        );
        assert!(calls.load(Ordering::SeqCst) >= 1);
    }

    // 3. Ollama at `http://ollama.local:<port>` (LocalNetwork) allows loopback/LAN,
    //    blocks metadata/CGNAT/public rebind.
    let (lan_ok_res, _) = StaticResolver::pair(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let ollama_lan = OpenAiProvider::new_with_resolver(
        &cfg(ProviderKind::Ollama, format!("http://ollama.local:{port}")),
        None,
        lan_ok_res,
    )
    .expect("construct LAN Ollama");
    assert!(ollama_lan.health_check().await.expect("lan health check"));

    for bad_ip in [
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V6("fd00:ec2::254".parse().unwrap()),
        IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)),
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
    ] {
        let (bad_res, calls) = StaticResolver::pair(vec![bad_ip]);
        let ollama_lan = OpenAiProvider::new_with_resolver(
            &cfg(ProviderKind::Ollama, format!("http://ollama.local:{port}")),
            None,
            bad_res,
        )
        .expect("construct LAN Ollama");
        assert!(
            !ollama_lan.health_check().await.expect("blocked"),
            "LAN Ollama must reject rebind to {bad_ip}"
        );
        assert!(calls.load(Ordering::SeqCst) >= 1);
    }

    // 4. Direct ValidatingDnsResolver policy verification.
    let (dummy, _) = StaticResolver::pair(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    assert_eq!(
        ValidatingDnsResolver::with_resolver(dummy, DnsPolicy::PublicOnly).policy(),
        DnsPolicy::PublicOnly
    );

    // 5. Local discovery rejects blocked metadata URLs without probing.
    let report = detect_local_servers_at(
        "http://[fd00:ec2::254]:11434",
        "http://169.254.169.254/v1",
        Duration::from_millis(100),
    )
    .await;
    assert!(!report.ollama.online);
    assert!(!report.lm_studio.online);
}
