use super::*;

// ===========================================================================
// 2. Concurrent Strict-Loopback Local Runtime Discovery Wire Tests
// ===========================================================================

#[tokio::test]
async fn discover_local_runtimes_at_probes_multiple_engines_concurrently_and_filters_embeddings() {
    let saw_auth_header = Arc::new(AtomicUsize::new(0));
    let auth_ollama = Arc::clone(&saw_auth_header);
    let auth_vllm = Arc::clone(&saw_auth_header);

    let ollama_app = Router::new().route(
        "/api/tags",
        get(move |headers: HeaderMap| {
            let auth = Arc::clone(&auth_ollama);
            async move {
                if headers.contains_key("authorization") {
                    auth.fetch_add(1, Ordering::SeqCst);
                }
                axum::Json(json!({
                    "models": [
                        { "name": "qwen2.5-coder:14b" },
                        { "name": "nomic-embed-text:latest" },
                        { "model": "deepseek-r1:14b" }
                    ]
                }))
            }
        }),
    );

    let vllm_app = Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| {
            let auth = Arc::clone(&auth_vllm);
            async move {
                if headers.contains_key("authorization") {
                    auth.fetch_add(1, Ordering::SeqCst);
                }
                axum::Json(json!({
                    "object": "list",
                    "data": [
                        { "id": "meta-llama/Llama-3.3-70B-Instruct", "owned_by": "vllm", "max_model_len": 131072 },
                        { "id": "BAAI/bge-large-en-embed", "owned_by": "vllm" }
                    ]
                }))
            }
        }),
    );

    let llamacpp_app = Router::new().route(
        "/v1/models",
        get(|| async {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .header("server", "llama.cpp")
                .body(Body::from(
                    json!({
                        "data": [{ "id": "qwen3-32b-q4_k_m.gguf", "owned_by": "llamacpp" }]
                    })
                    .to_string(),
                ))
                .expect("llamacpp response")
        }),
    );

    let ollama_base = spawn_mock(ollama_app).await;
    let vllm_base = spawn_mock(vllm_app).await;
    let llamacpp_base = spawn_mock(llamacpp_app).await;

    // Bind and immediately drop a loopback listener to obtain a closed port.
    let closed_port = {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ephemeral port");
        l.local_addr().expect("addr").port()
    };

    let targets = vec![
        LocalRuntimeTarget {
            preset_id: "ollama".into(),
            display_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: ollama_base.clone(),
            probe_kind: LocalProbeKind::OllamaTags,
        },
        LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{vllm_base}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "llamacpp".into(),
            display_name: "llama.cpp server".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{llamacpp_base}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "jan".into(),
            display_name: "Jan".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("http://127.0.0.1:{closed_port}/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
    ];

    let found = discover_local_runtimes_at(&targets, Duration::from_millis(800))
        .await
        .expect("loopback targets valid");

    assert_eq!(saw_auth_header.load(Ordering::SeqCst), 0);
    assert_eq!(found.len(), 3);

    let ollama = found
        .iter()
        .find(|r| r.preset_id == "ollama")
        .expect("ollama");
    assert!(ollama.online);
    assert_eq!(ollama.models.len(), 2);
    assert!(ollama.models.iter().any(|m| m.id == "qwen2.5-coder:14b"));
    assert!(
        ollama
            .models
            .iter()
            .any(|m| m.id == "deepseek-r1:14b" && m.supports_reasoning)
    );
    assert!(!ollama.models.iter().any(|m| m.id.contains("embed")));

    let vllm = found.iter().find(|r| r.preset_id == "vllm").expect("vllm");
    assert_eq!(vllm.models.len(), 1);
    assert_eq!(vllm.models[0].context_window, 131_072);
    assert_eq!(vllm.detected_server.as_deref(), Some("vllm"));

    let llama = found
        .iter()
        .find(|r| r.preset_id == "llamacpp")
        .expect("llamacpp");
    assert_eq!(llama.detected_server.as_deref(), Some("llama.cpp"));
    assert_eq!(llama.models.len(), 1);
    assert!(llama.models[0].supports_reasoning);

    // Every discovered runtime builds a working LlmProvider cleanly.
    for rt in &found {
        let cfg = rt.to_provider_config();
        assert!(build_provider(&cfg, None).is_ok());
    }
}

#[tokio::test]
async fn discover_local_runtimes_koboldcpp_falls_back_to_native_model_endpoint() {
    let app = Router::new()
        .route("/v1/models", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/api/v1/model",
            get(|| async {
                axum::Json(json!({ "result": "koboldcpp/Mistral-Small-24B-Instruct" }))
            }),
        );
    let base = spawn_mock(app).await;

    let targets = vec![LocalRuntimeTarget {
        preset_id: "koboldcpp".into(),
        display_name: "KoboldCpp".into(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: format!("{base}/v1"),
        probe_kind: LocalProbeKind::KoboldCpp,
    }];

    let found = discover_local_runtimes_at(&targets, Duration::from_millis(500))
        .await
        .expect("valid loopback");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].preset_id, "koboldcpp");
    assert_eq!(found[0].models.len(), 1);
    assert_eq!(
        found[0].models[0].id,
        "koboldcpp/Mistral-Small-24B-Instruct"
    );
}

#[tokio::test]
async fn discover_local_runtimes_enforces_bounded_timeout_for_stalled_servers() {
    let slow_app = Router::new().route(
        "/v1/models",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            axum::Json(json!({ "data": [{ "id": "late-model" }] }))
        }),
    );
    let base = spawn_mock(slow_app).await;

    let targets = vec![LocalRuntimeTarget {
        preset_id: "vllm".into(),
        display_name: "vLLM".into(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: format!("{base}/v1"),
        probe_kind: LocalProbeKind::OpenAiModels,
    }];

    let start = Instant::now();
    let found = discover_local_runtimes_at(&targets, Duration::from_millis(150))
        .await
        .expect("valid loopback");
    let elapsed = start.elapsed();

    assert!(found.is_empty(), "stalled server must time out cleanly");
    assert!(
        elapsed < Duration::from_secs(1),
        "discovery exceeded bounded timeout: {elapsed:?}"
    );
}

#[tokio::test]
async fn discover_local_runtimes_never_follows_redirects_and_ignores_bad_responses() {
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let redirect_hits_srv = Arc::clone(&redirect_hits);

    let app = Router::new()
        .route(
            "/redir/v1/models",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header("location", "/secret-target")
                    .body(Body::empty())
                    .expect("redirect")
            }),
        )
        .route(
            "/secret-target",
            get(move || {
                let hits = Arc::clone(&redirect_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({ "data": [{ "id": "should-not-follow" }] }))
                }
            }),
        )
        .route(
            "/err500/v1/models",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        )
        .route("/html/v1/models", get(|| async { "<html>not json</html>" }))
        .route(
            "/wrongshape/v1/models",
            get(|| async { axum::Json(json!({ "ok": true })) }),
        );

    let base = spawn_mock(app).await;
    let targets = vec![
        LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{base}/redir/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "jan".into(),
            display_name: "Jan".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{base}/err500/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "localai".into(),
            display_name: "LocalAI".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{base}/html/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
        LocalRuntimeTarget {
            preset_id: "mlx-lm".into(),
            display_name: "MLX LM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: format!("{base}/wrongshape/v1"),
            probe_kind: LocalProbeKind::OpenAiModels,
        },
    ];

    let found = discover_local_runtimes_at(&targets, Duration::from_millis(500))
        .await
        .expect("valid loopback targets");
    assert!(found.is_empty());
    assert_eq!(
        redirect_hits.load(Ordering::SeqCst),
        0,
        "local runtime probes must never follow redirects"
    );
}

#[tokio::test]
async fn discover_local_runtimes_strictly_blocks_ssrf_non_loopback_urls() {
    let blocked = [
        "http://192.168.1.10:8080/v1",
        "http://10.0.0.1:11434",
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.169.254/v1",
        "https://api.openai.com/v1",
        "http://0.0.0.0:8080/v1",
        "http://[::]:8080/v1",
        "http://evil.localhost:8080/v1",
        "http://user:pass@127.0.0.1:8080/v1",
        "http://127.0.0.1:8080/v1?key=abc",
        "file:///etc/passwd",
    ];

    for bad_url in blocked {
        assert!(
            matches!(
                validate_loopback_probe_url(bad_url),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected SSRF block for `{bad_url}`"
        );

        let targets = vec![LocalRuntimeTarget {
            preset_id: "vllm".into(),
            display_name: "vLLM".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: bad_url.to_owned(),
            probe_kind: LocalProbeKind::OpenAiModels,
        }];
        let err = discover_local_runtimes_at(&targets, Duration::from_millis(200))
            .await
            .expect_err("non-loopback target must fail before network I/O");
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
    }

    // Literal loopback forms pass.
    for ok_url in [
        "http://127.0.0.1:8080/v1",
        "http://[::1]:8080/v1",
        "http://localhost:11434",
    ] {
        assert!(validate_loopback_probe_url(ok_url).is_ok());
    }
}

#[tokio::test]
async fn default_local_runtime_targets_all_pass_strict_loopback_validation() {
    let targets = default_local_runtime_targets();
    assert_eq!(targets.len(), 8);
    for target in &targets {
        assert!(
            validate_loopback_probe_url(&target.base_url).is_ok(),
            "default target `{}` failed loopback check",
            target.preset_id
        );
    }

    // Smoke test top-level discover_local_runtimes with tight timeout.
    let start = Instant::now();
    let _discovered = discover_local_runtimes(Duration::from_millis(80)).await;
    assert!(start.elapsed() < Duration::from_secs(2));
}
