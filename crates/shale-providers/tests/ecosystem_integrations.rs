//! Comprehensive unit and wire integration tests for the expanded provider
//! presets catalog, strict-loopback local runtime discovery, and read-only
//! external desktop/IDE config importers.
//!
//! All network tests run exclusively against ephemeral `127.0.0.1:0` `axum`
//! mock servers with zero external network access.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use serde_json::json;
use shale_core::mcp::McpTransport;
use shale_core::provider::{ProviderKind, SecretKey};
use shale_providers::{
    ExternalAppKind, ImportedMcpTransport, LocalProbeKind, LocalRuntimeTarget,
    MAX_CONFIG_IMPORT_BYTES, PresetCategory, ProviderError, TargetPlatform, azure_openai_base_url,
    build_provider, builtin_provider_presets, cloudflare_ai_gateway_base_url,
    default_external_config_paths, default_local_runtime_targets,
    detect_and_import_external_config, discover_local_runtimes, discover_local_runtimes_at,
    external_config_paths_for_platform, find_provider_preset, find_provider_preset_by_url,
    import_claude_desktop_mcp_json, import_continue_config_json, import_cursor_mcp_json,
    import_vscode_mcp_json, import_zed_settings_json, is_secret_env_key, is_secret_header_name,
    looks_like_secret_value, presets_by_category, read_api_key_with, validate_loopback_probe_url,
};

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

// ===========================================================================
// 1. Expanded Provider Presets Catalog & URL Validation
// ===========================================================================

#[test]
fn all_29_curated_presets_exist_with_unique_ids_and_valid_metadata() {
    let presets = builtin_provider_presets();
    assert_eq!(presets.len(), 29);

    // Original 4 stay first for backward-compatible index stability.
    assert_eq!(presets[0].id, "groq");
    assert_eq!(presets[1].id, "deepseek");
    assert_eq!(presets[2].id, "together");
    assert_eq!(presets[3].id, "mistral");

    let mut seen_ids = std::collections::HashSet::new();
    for preset in &presets {
        assert!(
            seen_ids.insert(preset.id.clone()),
            "duplicate preset id `{}`",
            preset.id
        );
        assert!(!preset.display_name.is_empty());
        assert!(!preset.description.is_empty());
        assert!(!preset.keychain_account.is_empty());
        assert!(preset.docs_url.starts_with("https://"));
        assert!(
            preset.validate().is_ok(),
            "preset `{}` failed validation: {:?}",
            preset.id,
            preset.validate()
        );
        assert!(
            !preset.default_models.is_empty(),
            "preset `{}` must include default models",
            preset.id
        );
        for model in &preset.default_models {
            assert!(!model.id.is_empty());
            assert!(model.context_window > 0);
            assert!(model.max_output_tokens > 0);
            assert!(model.pricing.is_some());
        }

        // Every preset converts to a valid ProviderConfig and builds an LlmProvider.
        let cfg = preset.to_provider_config();
        let key = if preset.requires_api_key {
            Some(SecretKey::new(format!("sk-valid-{}", preset.id)))
        } else {
            None
        };
        assert!(
            build_provider(&cfg, key).is_ok(),
            "build_provider failed for preset `{}`",
            preset.id
        );
    }
}

#[test]
fn cloud_and_fast_inference_presets_have_verified_endpoints_and_env_hints() {
    let expected = [
        (
            "perplexity",
            "https://api.perplexity.ai",
            "PERPLEXITY_API_KEY",
        ),
        ("xai", "https://api.x.ai/v1", "XAI_API_KEY"),
        (
            "fireworks",
            "https://api.fireworks.ai/inference/v1",
            "FIREWORKS_API_KEY",
        ),
        ("cerebras", "https://api.cerebras.ai/v1", "CEREBRAS_API_KEY"),
        (
            "sambanova",
            "https://api.sambanova.ai/v1",
            "SAMBANOVA_API_KEY",
        ),
        (
            "cohere",
            "https://api.cohere.ai/compatibility/v1",
            "COHERE_API_KEY",
        ),
        (
            "github-models",
            "https://models.inference.ai.azure.com",
            "GITHUB_TOKEN",
        ),
        (
            "huggingface",
            "https://router.huggingface.co/v1",
            "HF_TOKEN",
        ),
        (
            "nvidia-nim",
            "https://integrate.api.nvidia.com/v1",
            "NVIDIA_API_KEY",
        ),
        (
            "hyperbolic",
            "https://api.hyperbolic.xyz/v1",
            "HYPERBOLIC_API_KEY",
        ),
        (
            "nebius",
            "https://api.studio.nebius.com/v1",
            "NEBIUS_API_KEY",
        ),
        (
            "siliconflow",
            "https://api.siliconflow.cn/v1",
            "SILICONFLOW_API_KEY",
        ),
        (
            "novita",
            "https://api.novita.ai/v3/openai",
            "NOVITA_API_KEY",
        ),
    ];

    for (id, expected_url, expected_env) in expected {
        let preset = find_provider_preset(id).unwrap_or_else(|| panic!("missing preset `{id}`"));
        assert_eq!(preset.category, PresetCategory::Cloud);
        assert_eq!(preset.kind, ProviderKind::OpenAiCompatible);
        assert_eq!(preset.base_url, expected_url);
        assert_eq!(preset.api_key_env_hint, expected_env);
        assert!(preset.requires_api_key);
        assert!(!preset.is_local());
        assert!(!preset.url_is_template);
    }

    let xai = find_provider_preset("xai").expect("xai");
    assert!(
        xai.find_model("grok-3-mini")
            .expect("grok-3-mini")
            .supports_reasoning
    );
    assert!(
        xai.find_model("grok-2-vision-1212")
            .expect("grok vision")
            .supports_vision
    );
    let perplexity = find_provider_preset("perplexity").expect("perplexity");
    assert!(
        perplexity
            .find_model("sonar-reasoning-pro")
            .expect("sonar reasoning")
            .supports_reasoning
    );
}

#[test]
fn gateway_presets_and_template_url_builders_validate_and_reject_injection() {
    let litellm = find_provider_preset("litellm").expect("litellm");
    assert_eq!(litellm.category, PresetCategory::Gateway);
    assert_eq!(litellm.base_url, "http://127.0.0.1:4000/v1");
    assert!(!litellm.requires_api_key);

    let azure = find_provider_preset("azure-openai").expect("azure-openai");
    assert_eq!(azure.category, PresetCategory::Gateway);
    assert!(azure.url_is_template);
    assert_eq!(azure.api_key_env_hint, "AZURE_OPENAI_API_KEY");

    let vercel = find_provider_preset("vercel-ai-gateway").expect("vercel");
    assert_eq!(vercel.category, PresetCategory::Gateway);
    assert_eq!(vercel.base_url, "https://ai-gateway.vercel.sh/v1");
    assert!(!vercel.url_is_template);

    let cf = find_provider_preset("cloudflare-ai-gateway").expect("cloudflare");
    assert_eq!(cf.category, PresetCategory::Gateway);
    assert!(cf.url_is_template);

    // Valid template expansion
    assert_eq!(
        azure_openai_base_url("contoso-prod", None).expect("azure v1 url"),
        "https://contoso-prod.openai.azure.com/openai/v1"
    );
    assert_eq!(
        azure_openai_base_url("contoso-prod", Some("gpt-4o-deploy")).expect("azure deploy url"),
        "https://contoso-prod.openai.azure.com/openai/deployments/gpt-4o-deploy"
    );
    assert_eq!(
        cloudflare_ai_gateway_base_url("acc_1234", "prod-gw").expect("cf url"),
        "https://gateway.ai.cloudflare.com/v1/acc_1234/prod-gw/compat"
    );

    // Reject SSRF / injection in template variables
    for bad in ["", "-bad", "bad-", "evil.com/x#", "foo@bar", "a/b"] {
        assert!(
            azure_openai_base_url(bad, None).is_err(),
            "expected Azure resource rejection for `{bad}`"
        );
    }
    assert!(azure_openai_base_url("valid-res", Some("../etc")).is_err());
    assert!(cloudflare_ai_gateway_base_url("../evil", "gw").is_err());
    assert!(cloudflare_ai_gateway_base_url("acc", "gw?key=1").is_err());
}

#[test]
fn local_runtime_presets_use_strict_loopback_and_zero_cost_pricing() {
    let expected = [
        ("ollama", ProviderKind::Ollama, "http://127.0.0.1:11434"),
        (
            "lm-studio",
            ProviderKind::LmStudio,
            "http://127.0.0.1:1234/v1",
        ),
        (
            "llamacpp",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8080/v1",
        ),
        (
            "vllm",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8000/v1",
        ),
        (
            "jan",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:1337/v1",
        ),
        (
            "localai",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8080/v1",
        ),
        (
            "mlx-lm",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:8080/v1",
        ),
        (
            "koboldcpp",
            ProviderKind::OpenAiCompatible,
            "http://127.0.0.1:5001/v1",
        ),
    ];

    for (id, kind, url) in expected {
        let preset = find_provider_preset(id).unwrap_or_else(|| panic!("missing local `{id}`"));
        assert_eq!(preset.category, PresetCategory::Local);
        assert_eq!(preset.kind, kind);
        assert_eq!(preset.base_url, url);
        assert!(preset.is_local());
        assert!(!preset.requires_api_key);
        for m in &preset.default_models {
            let p = m.pricing.expect("local pricing present");
            assert_eq!(p.input_per_million_usd, 0.0);
            assert_eq!(p.output_per_million_usd, 0.0);
        }
    }
}

#[test]
fn preset_lookup_aliases_and_url_matching_cover_ecosystem() {
    let alias_cases = [
        ("grok", "xai"),
        ("X-AI", "xai"),
        ("pplx", "perplexity"),
        ("fireworks-ai", "fireworks"),
        ("samba-nova", "sambanova"),
        ("gh-models", "github-models"),
        ("hf", "huggingface"),
        ("nim", "nvidia-nim"),
        ("nebius-studio", "nebius"),
        ("silicon-flow", "siliconflow"),
        ("novita_ai", "novita"),
        ("litellm-proxy", "litellm"),
        ("azure", "azure-openai"),
        ("vercel", "vercel-ai-gateway"),
        ("cf-ai-gateway", "cloudflare-ai-gateway"),
        ("lmstudio", "lm-studio"),
        ("llama.cpp", "llamacpp"),
        ("llama-server", "llamacpp"),
        ("mlx", "mlx-lm"),
        ("kobold", "koboldcpp"),
    ];
    for (alias, expected_id) in alias_cases {
        let found = find_provider_preset(alias)
            .unwrap_or_else(|| panic!("alias `{alias}` should resolve to `{expected_id}`"));
        assert_eq!(found.id, expected_id);
    }

    let url_cases = [
        ("https://api.x.ai/v1", "xai"),
        ("https://api.perplexity.ai", "perplexity"),
        ("https://models.inference.ai.azure.com", "github-models"),
        ("https://my-corp.openai.azure.com/openai/v1", "azure-openai"),
        (
            "https://gateway.ai.cloudflare.com/v1/a/b/compat",
            "cloudflare-ai-gateway",
        ),
        ("http://127.0.0.1:11434", "ollama"),
        ("http://localhost:1234/v1", "lm-studio"),
        ("http://127.0.0.1:8000/v1", "vllm"),
        ("http://127.0.0.1:1337/v1", "jan"),
        ("http://127.0.0.1:5001/v1", "koboldcpp"),
        ("http://127.0.0.1:4000/v1", "litellm"),
    ];
    for (url, expected_id) in url_cases {
        let found = find_provider_preset_by_url(url)
            .unwrap_or_else(|| panic!("url `{url}` should resolve to `{expected_id}`"));
        assert_eq!(found.id, expected_id);
    }
    assert!(find_provider_preset_by_url("https://unknown.example.com/v1").is_none());
}

#[test]
fn preset_url_validation_rejects_plaintext_remote_ssrf_and_embedded_credentials() {
    let mut cloud = find_provider_preset("xai").expect("xai");
    for bad_url in [
        "http://api.x.ai/v1",
        "http://127.0.0.1:8080/v1", // Cloud presets must strictly require https://
        "https://169.254.169.254/v1",
        "https://user:pass@api.x.ai/v1",
        "https://api.x.ai/v1?key=secret",
        "ftp://api.x.ai/v1",
    ] {
        cloud.base_url = bad_url.to_owned();
        assert!(
            matches!(cloud.validate(), Err(ProviderError::InvalidConfig(_))),
            "cloud preset must reject `{bad_url}`"
        );
    }

    // Even local presets reject non-loopback HTTP (LAN or cloud metadata) in validate().
    let mut local = find_provider_preset("vllm").expect("vllm");
    for bad_local in [
        "http://192.168.1.50:8000/v1",
        "http://169.254.169.254:8000/v1",
        "http://0.0.0.0:8000/v1",
    ] {
        local.base_url = bad_local.to_owned();
        assert!(
            matches!(local.validate(), Err(ProviderError::InvalidConfig(_))),
            "local preset must reject `{bad_local}`"
        );
    }

    // Docs URL must always be HTTPS.
    let mut bad_docs = find_provider_preset("groq").expect("groq");
    bad_docs.docs_url = "http://console.groq.com/docs".to_owned();
    assert!(bad_docs.validate().is_err());
}

#[test]
fn read_only_env_api_key_lookup_wraps_in_secret_key_and_redacts_debug() {
    let preset = find_provider_preset("xai").expect("xai");
    let canary = "xai-CANARY-SECRET-KEY-987654";

    let key = preset
        .read_env_api_key_with(|var| {
            assert_eq!(var, "XAI_API_KEY");
            Some(format!("  {canary} \n"))
        })
        .expect("non-empty key returned");
    assert_eq!(key.expose(), canary);
    assert!(!format!("{key:?}").contains(canary));
    assert!(!format!("{key}").contains(canary));

    // Whitespace-only or unset env var returns None.
    assert!(
        preset
            .read_env_api_key_with(|_| Some("   ".to_owned()))
            .is_none()
    );
    assert!(preset.read_env_api_key_with(|_| None).is_none());

    // Local preset with empty env hint returns None without invoking lookup.
    let ollama = find_provider_preset("ollama").expect("ollama");
    assert!(
        ollama
            .read_env_api_key_with(|_| panic!("lookup must not run for empty hint"))
            .is_none()
    );

    // Invalid env variable identifiers are rejected cleanly.
    for bad_name in ["", "123_BAD", "BAD-NAME", "FOO=BAR", "KEY\0INJECT"] {
        assert!(
            read_api_key_with(bad_name, |_| Some("secret".to_owned())).is_none(),
            "invalid env var `{bad_name:?}` must return None"
        );
    }
}

#[test]
fn presets_by_category_partitions_entire_catalog() {
    let all = builtin_provider_presets();
    let cloud = presets_by_category(PresetCategory::Cloud);
    let gateway = presets_by_category(PresetCategory::Gateway);
    let local = presets_by_category(PresetCategory::Local);

    assert_eq!(cloud.len(), 17);
    assert_eq!(gateway.len(), 4);
    assert_eq!(local.len(), 8);
    assert_eq!(cloud.len() + gateway.len() + local.len(), all.len());
}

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

// ===========================================================================
// 3. External App Config Importers (Claude Desktop, Cursor, VS Code, Zed, Continue)
// ===========================================================================

#[test]
fn claude_desktop_import_parses_stdio_servers_and_separates_secret_env_vars() {
    let raw = r#"{
        "mcpServers": {
            "github": {
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": {
                    "NODE_ENV": "production",
                    "PWD": "/workspace/demo",
                    "LOG_LEVEL": "info",
                    "GITHUB_PERSONAL_ACCESS_TOKEN": "ghp_claude_secret_token_123",
                    "OPENAI_API_KEY": "sk-claude-secret-key-456",
                    "DATABASE_URL": "postgres://user:pass@db.example.com/app",
                    "CUSTOM_BENIGN_NAME": "sk-sneaky-token-under-benign-key"
                }
            },
            "filesystem": {
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp/work"],
                "disabled": true
            }
        }
    }"#;

    let servers = import_claude_desktop_mcp_json(raw).expect("valid claude config");
    assert_eq!(servers.len(), 2);

    let fs = servers.iter().find(|s| s.id == "filesystem").expect("fs");
    assert!(!fs.enabled);
    assert_eq!(fs.source, ExternalAppKind::ClaudeDesktop);
    assert!(fs.secret_env_vars.is_empty());

    let gh = servers.iter().find(|s| s.id == "github").expect("github");
    assert!(gh.enabled);
    assert_eq!(gh.secret_env_vars.len(), 4);
    assert_eq!(
        gh.secret_env_vars
            .get("GITHUB_PERSONAL_ACCESS_TOKEN")
            .expect("gh token")
            .expose(),
        "ghp_claude_secret_token_123"
    );
    assert!(gh.secret_env_vars.contains_key("OPENAI_API_KEY"));
    assert!(gh.secret_env_vars.contains_key("DATABASE_URL"));
    assert!(gh.secret_env_vars.contains_key("CUSTOM_BENIGN_NAME"));
    assert_eq!(
        gh.keychain_account_for_env("GITHUB_PERSONAL_ACCESS_TOKEN"),
        "mcp:github:env:github-personal-access-token"
    );

    // Non-secret env stays in transport and converted McpServerConfig has zero secrets.
    let ImportedMcpTransport::Stdio { command, args, env } = &gh.transport else {
        panic!("expected stdio transport");
    };
    assert_eq!(command, "npx");
    assert_eq!(args, &["-y", "@modelcontextprotocol/server-github"]);
    assert_eq!(env.get("NODE_ENV").map(String::as_str), Some("production"));
    assert_eq!(env.get("PWD").map(String::as_str), Some("/workspace/demo"));
    assert_eq!(env.get("LOG_LEVEL").map(String::as_str), Some("info"));
    assert_eq!(env.len(), 3);

    let mcp_cfg = gh.to_mcp_server_config();
    let serialized = serde_json::to_string(&mcp_cfg).expect("serialize McpServerConfig");
    assert!(!serialized.contains("ghp_claude_secret_token_123"));
    assert!(!serialized.contains("sk-claude-secret-key-456"));
    assert!(!serialized.contains("sk-sneaky-token-under-benign-key"));
    assert!(!serialized.contains("postgres://user:pass"));
}

#[test]
fn claude_desktop_import_rejects_malformed_and_http_inputs() {
    let cases = [
        "{not json",
        "[]",
        "{}",
        r#"{"mcpServers": []}"#,
        r#"{"mcpServers": {"bad": "not-an-object"}}"#,
        r#"{"mcpServers": {"bad": {"args": ["-y"]}}}"#,
        r#"{"mcpServers": {"bad": {"command": ""}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx", "args": [123]}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx", "env": ["bad"]}}}"#,
        r#"{"mcpServers": {"bad": {"command": "npx\nrm"}}}"#,
        r#"{"mcpServers": {"remote": {"url": "https://mcp.example.com/sse"}}}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_claude_desktop_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected InvalidConfig for `{raw}`"
        );
    }
}

#[test]
fn cursor_import_parses_stdio_and_http_sse_with_secret_header_isolation() {
    let raw = r#"{
        // Cursor MCP config with JSONC comments and trailing commas
        "mcpServers": {
            "git-local": {
                "command": "uvx",
                "args": ["mcp-server-git", "--repository", "."],
                "env": {
                    "RUST_LOG": "warn",
                    "GIT_TOKEN": "ghp_cursor_git_token",
                },
            },
            "remote-docs": {
                "type": "sse",
                "url": "https://mcp.docs.example.com/sse",
                "headers": {
                    "Authorization": "Bearer cursor_secret_bearer_777",
                    "X-Api-Key": "sk-cursor-hdr-888",
                    "X-Workspace": "platform",
                    "Accept": "text/event-stream",
                },
            },
            "local-http": {
                "url": "http://127.0.0.1:3001/mcp",
            },
        },
    }"#;

    let servers = import_cursor_mcp_json(raw).expect("valid cursor config");
    assert_eq!(servers.len(), 3);

    let remote = servers
        .iter()
        .find(|s| s.id == "remote-docs")
        .expect("remote-docs");
    assert_eq!(remote.source, ExternalAppKind::Cursor);
    assert_eq!(remote.secret_headers.len(), 2);
    assert_eq!(
        remote
            .secret_headers
            .get("Authorization")
            .expect("auth")
            .expose(),
        "Bearer cursor_secret_bearer_777"
    );
    assert_eq!(
        remote.keychain_account_for_header("X-Api-Key"),
        "mcp:remote-docs:header:x-api-key"
    );

    let ImportedMcpTransport::Http {
        url,
        headers,
        protocol_hint,
    } = &remote.transport
    else {
        panic!("expected http transport");
    };
    assert_eq!(url, "https://mcp.docs.example.com/sse");
    assert_eq!(protocol_hint.as_deref(), Some("sse"));
    assert_eq!(headers.len(), 2);
    assert_eq!(
        headers.get("X-Workspace").map(String::as_str),
        Some("platform")
    );

    let converted = remote.to_mcp_server_config();
    assert!(matches!(converted.transport, McpTransport::Http { .. }));
    let serialized = serde_json::to_string(&converted).expect("serialize");
    assert!(!serialized.contains("cursor_secret_bearer_777"));
    assert!(!serialized.contains("sk-cursor-hdr-888"));

    let local_http = servers
        .iter()
        .find(|s| s.id == "local-http")
        .expect("local-http");
    assert!(matches!(
        local_http.transport,
        ImportedMcpTransport::Http { ref url, .. } if url == "http://127.0.0.1:3001/mcp"
    ));
}

#[test]
fn cursor_import_rejects_unsafe_mcp_urls_ssrf_and_query_credentials() {
    let bad_configs = [
        r#"{"mcpServers": {"s": {"url": "http://mcp.remote.example.com/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://169.254.169.254/latest/meta-data"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://metadata.google.internal/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://admin:pass@mcp.example.com/sse"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://mcp.example.com/sse?api_key=leak123"}}}"#,
        r#"{"mcpServers": {"s": {"url": "file:///etc/passwd"}}}"#,
        r#"{"mcpServers": {"s": {"url": "https://mcp.example.com/sse", "headers": {"X-Bad": "a\r\nb"}}}}"#,
    ];

    for raw in bad_configs {
        assert!(
            matches!(
                import_cursor_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Cursor URL/header rejection for `{raw}`"
        );
    }
}

#[test]
fn vscode_import_parses_servers_map_nested_mcp_and_input_placeholders() {
    let vscode_mcp = r#"{
        /* VS Code workspace MCP config */
        "inputs": [
            { "type": "promptString", "id": "gh_token", "password": true }
        ],
        "servers": {
            "github": {
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-github"],
                "env": {
                    "GITHUB_PERSONAL_ACCESS_TOKEN": "${input:gh_token}",
                    "DEBUG": "0",
                }
            },
            "cloud-mcp": {
                "type": "http",
                "url": "https://mcp.cloud.example.com/v1",
                "headers": {
                    "Authorization": "${env:MCP_AUTH_HEADER}",
                    "X-Team": "core",
                }
            }
        }
    }"#;

    let servers = import_vscode_mcp_json(vscode_mcp).expect("valid vscode mcp.json");
    assert_eq!(servers.len(), 2);

    let gh = servers.iter().find(|s| s.id == "github").expect("github");
    assert_eq!(gh.source, ExternalAppKind::VsCode);
    assert!(
        gh.secret_env_vars
            .contains_key("GITHUB_PERSONAL_ACCESS_TOKEN")
    );
    assert!(
        gh.warnings.iter().any(|w| w.contains("placeholder")),
        "expected placeholder warning"
    );

    let cloud = servers
        .iter()
        .find(|s| s.id == "cloud-mcp")
        .expect("cloud-mcp");
    assert!(cloud.secret_headers.contains_key("Authorization"));
    assert!(cloud.warnings.iter().any(|w| w.contains("placeholder")));

    // Nested `mcp.servers` inside VS Code settings.json is also supported.
    let nested = r#"{
        "editor.fontSize": 14,
        "mcp": {
            "servers": {
                "sqlite": {
                    "command": "uvx",
                    "args": ["mcp-server-sqlite", "--db-path", "app.db"]
                }
            }
        }
    }"#;
    let nested_servers = import_vscode_mcp_json(nested).expect("nested vscode settings");
    assert_eq!(nested_servers.len(), 1);
    assert_eq!(nested_servers[0].id, "sqlite");
}

#[test]
fn vscode_import_rejects_malformed_inputs() {
    for raw in [
        "{}",
        r#"{"servers": []}"#,
        r#"{"servers": {"bad": {"type": "websocket", "url": "wss://example.com"}}}"#,
        r#"{"servers": {"bad": {"type": "http"}}}"#,
        "not json at all",
    ] {
        assert!(
            matches!(
                import_vscode_mcp_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected VS Code rejection for `{raw}`"
        );
    }
}

#[test]
fn zed_settings_import_parses_jsonc_context_servers_both_shapes_and_language_models() {
    let raw = r#"{
        // Zed user settings.json with JSONC comments and trailing commas
        "theme": "One Dark",
        "context_servers": {
            "nested-server": {
                "command": {
                    "path": "/usr/local/bin/mcp-postgres",
                    "args": ["--readonly"],
                    "env": {
                        "DATABASE_URL": "postgres://admin:zedpass@localhost/prod",
                        "RUST_LOG": "info",
                    },
                },
            },
            "flat-server": {
                "source": "custom",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-memory"],
                "enabled": false,
            },
            "remote-zed-mcp": {
                "url": "https://mcp.zed.example.com/v1",
                "headers": {
                    "Authorization": "Bearer zed_mcp_tok_999",
                    "X-Client": "zed",
                },
            },
        },
        "language_models": {
            "openai_compatible": {
                "Groq Fast": {
                    "api_url": "https://api.groq.com/openai/v1",
                    "api_key": "gsk_zed_secret_key_123",
                    "available_models": [
                        { "name": "llama-3.3-70b-versatile", "display_name": "Llama 3.3 70B" },
                        { "name": "qwen-qwq-32b" },
                    ],
                },
            },
            "ollama": {
                "api_url": "http://127.0.0.1:11434",
                "available_models": [
                    { "name": "qwen2.5-coder:14b" },
                ],
            },
        },
    }"#;

    let imported = import_zed_settings_json(raw).expect("valid zed settings");
    assert_eq!(imported.mcp_servers.len(), 3);
    assert_eq!(imported.provider_models.len(), 3);

    let nested = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "nested-server")
        .expect("nested-server");
    assert_eq!(nested.source, ExternalAppKind::Zed);
    assert!(nested.secret_env_vars.contains_key("DATABASE_URL"));
    assert!(matches!(
        &nested.transport,
        ImportedMcpTransport::Stdio { command, args, env }
            if command == "/usr/local/bin/mcp-postgres"
                && args == &["--readonly"]
                && env.get("RUST_LOG").map(String::as_str) == Some("info")
                && !env.contains_key("DATABASE_URL")
    ));

    let flat = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "flat-server")
        .expect("flat-server");
    assert!(!flat.enabled);

    let remote = imported
        .mcp_servers
        .iter()
        .find(|s| s.id == "remote-zed-mcp")
        .expect("remote-zed-mcp");
    assert!(remote.secret_headers.contains_key("Authorization"));

    let groq_model = imported
        .provider_models
        .iter()
        .find(|m| m.model_id == "llama-3.3-70b-versatile")
        .expect("groq model");
    assert_eq!(groq_model.preset_id.as_deref(), Some("groq"));
    assert_eq!(groq_model.keychain_account, "provider:groq");
    assert_eq!(
        groq_model.api_key.as_ref().expect("api key").expose(),
        "gsk_zed_secret_key_123"
    );
    let provider_cfg = groq_model.to_provider_config().expect("provider config");
    assert_eq!(provider_cfg.base_url, "https://api.groq.com/openai/v1");
    assert!(
        !serde_json::to_string(&provider_cfg)
            .expect("json")
            .contains("gsk_zed_secret_key_123")
    );

    let ollama_model = imported
        .provider_models
        .iter()
        .find(|m| m.model_id == "qwen2.5-coder:14b")
        .expect("ollama model");
    assert_eq!(ollama_model.provider_kind, ProviderKind::Ollama);
    assert_eq!(ollama_model.preset_id.as_deref(), Some("ollama"));
}

#[test]
fn zed_settings_import_rejects_malformed_context_servers_and_unsafe_provider_urls() {
    let cases = [
        r#"{"context_servers": []}"#,
        r#"{"context_servers": {"bad": {"command": {"args": []}}}}"#,
        r#"{"language_models": []}"#,
        r#"{"language_models": {"openai_compatible": {"bad": {"api_url": "http://api.example.com/v1", "available_models": [{"name": "m"}]}}}}"#,
        r#"{"language_models": {"openai_compatible": {"ssrf": {"api_url": "https://169.254.169.254/v1", "available_models": [{"name": "m"}]}}}}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_zed_settings_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Zed rejection for `{raw}`"
        );
    }
}

#[test]
fn continue_config_import_maps_providers_to_presets_and_isolates_api_keys() {
    let raw = r#"{
        "models": [
            {
                "title": "Groq Fast",
                "provider": "groq",
                "model": "llama-3.3-70b-versatile",
                "apiKey": "gsk_continue_secret_111"
            },
            {
                "title": "Claude Sonnet 4",
                "provider": "anthropic",
                "model": "claude-sonnet-4-20250514",
                "apiKey": "sk-ant-continue-222"
            },
            {
                "title": "Gemini 2.5 Pro",
                "provider": "gemini",
                "model": "gemini-2.5-pro",
                "apiKey": "AIzaContinueKey333"
            },
            {
                "title": "Local Ollama",
                "provider": "ollama",
                "model": "qwen2.5-coder:14b",
                "apiBase": "http://127.0.0.1:11434"
            },
            {
                "title": "Together via OpenAI Compat",
                "provider": "openai",
                "model": "deepseek-ai/DeepSeek-R1",
                "apiBase": "https://api.together.xyz/v1",
                "apiKey": "together_secret_444"
            },
            {
                "title": "llama.cpp local",
                "provider": "llama.cpp",
                "model": "default"
            },
            {
                "title": "Custom Vendor",
                "provider": "acme-llm",
                "model": "acme-v1",
                "apiBase": "https://api.acme.example.com/v1",
                "apiKey": "acme_secret_555"
            }
        ]
    }"#;

    let models = import_continue_config_json(raw).expect("valid continue config");
    assert_eq!(models.len(), 7);

    // Groq
    assert_eq!(models[0].preset_id.as_deref(), Some("groq"));
    assert_eq!(models[0].provider_kind, ProviderKind::OpenAiCompatible);
    assert_eq!(
        models[0].base_url.as_deref(),
        Some("https://api.groq.com/openai/v1")
    );
    assert_eq!(
        models[0].api_key.as_ref().expect("key").expose(),
        "gsk_continue_secret_111"
    );

    // Anthropic
    assert_eq!(models[1].provider_kind, ProviderKind::Anthropic);
    assert_eq!(models[1].keychain_account, "provider:anthropic");
    assert!(models[1].preset_id.is_none());

    // Gemini
    assert_eq!(models[2].provider_kind, ProviderKind::Google);
    assert_eq!(models[2].keychain_account, "provider:google");

    // Ollama
    assert_eq!(models[3].provider_kind, ProviderKind::Ollama);
    assert_eq!(models[3].preset_id.as_deref(), Some("ollama"));
    assert!(models[3].api_key.is_none());

    // OpenAI compat matched to Together by URL
    assert_eq!(models[4].preset_id.as_deref(), Some("together"));
    assert_eq!(models[4].keychain_account, "provider:together");

    // llama.cpp alias
    assert_eq!(models[5].preset_id.as_deref(), Some("llamacpp"));
    assert_eq!(
        models[5].base_url.as_deref(),
        Some("http://127.0.0.1:8080/v1")
    );

    // Unrecognized custom vendor warns gracefully and still builds a valid ProviderConfig
    assert_eq!(models[6].provider_kind, ProviderKind::OpenAiCompatible);
    assert!(!models[6].warnings.is_empty());
    for entry in &models {
        let cfg = entry.to_provider_config().expect("provider config");
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        assert!(!serialized.contains("gsk_continue_secret_111"));
        assert!(!serialized.contains("sk-ant-continue-222"));
        assert!(!serialized.contains("AIzaContinueKey333"));
        assert!(!serialized.contains("together_secret_444"));
        assert!(!serialized.contains("acme_secret_555"));
        assert!(build_provider(&cfg, entry.api_key.clone()).is_ok());
    }
}

#[test]
fn continue_config_import_rejects_malformed_models_and_unsafe_api_base() {
    let cases = [
        "{}",
        r#"{"models": {}}"#,
        r#"{"models": ["not-an-object"]}"#,
        r#"{"models": [{"model": "gpt-4o"}]}"#,
        r#"{"models": [{"provider": "openai"}]}"#,
        r#"{"models": [{"provider": "openai", "model": "gpt-4o", "apiBase": "http://api.example.com/v1"}]}"#,
        r#"{"models": [{"provider": "openai", "model": "gpt-4o", "apiBase": "https://169.254.169.254/v1"}]}"#,
    ];
    for raw in cases {
        assert!(
            matches!(
                import_continue_config_json(raw),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected Continue rejection for `{raw}`"
        );
    }
}

#[test]
fn unified_dispatcher_detects_all_five_apps_by_path_hint() {
    let claude = detect_and_import_external_config(
        Some("/Users/alice/Library/Application Support/Claude/claude_desktop_config.json"),
        r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","server-fs"]}}}"#,
    )
    .expect("claude");
    assert_eq!(claude.source, ExternalAppKind::ClaudeDesktop);
    assert_eq!(claude.mcp_servers.len(), 1);

    let cursor = detect_and_import_external_config(
        Some(r"C:\Users\alice\.cursor\mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"https://mcp.example.com/sse"}}}"#,
    )
    .expect("cursor");
    assert_eq!(cursor.source, ExternalAppKind::Cursor);
    assert_eq!(cursor.mcp_servers.len(), 1);

    let vscode = detect_and_import_external_config(
        Some("/workspace/.vscode/mcp.json"),
        r#"{"servers":{"git":{"command":"uvx","args":["mcp-server-git"]}}}"#,
    )
    .expect("vscode");
    assert_eq!(vscode.source, ExternalAppKind::VsCode);
    assert_eq!(vscode.mcp_servers.len(), 1);

    let zed = detect_and_import_external_config(
        Some("~/.config/zed/settings.json"),
        r#"{"context_servers":{"m":{"command":"npx","args":["mcp"]}}}"#,
    )
    .expect("zed");
    assert_eq!(zed.source, ExternalAppKind::Zed);
    assert_eq!(zed.mcp_servers.len(), 1);

    let cont = detect_and_import_external_config(
        Some("~/.continue/config.json"),
        r#"{"models":[{"provider":"groq","model":"llama-3.3-70b-versatile"}]}"#,
    )
    .expect("continue");
    assert_eq!(cont.source, ExternalAppKind::Continue);
    assert_eq!(cont.provider_models.len(), 1);
}

#[test]
fn unified_dispatcher_auto_detects_all_five_apps_without_path_hint() {
    let claude = detect_and_import_external_config(
        None,
        r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","server-fs"]}}}"#,
    )
    .expect("auto claude");
    assert_eq!(claude.source, ExternalAppKind::ClaudeDesktop);

    let cursor = detect_and_import_external_config(
        None,
        r#"{"mcpServers":{"remote":{"url":"https://mcp.example.com/sse"}}}"#,
    )
    .expect("auto cursor");
    assert_eq!(cursor.source, ExternalAppKind::Cursor);

    let vscode = detect_and_import_external_config(
        None,
        r#"{"servers":{"git":{"command":"uvx","args":["mcp-server-git"]}}}"#,
    )
    .expect("auto vscode");
    assert_eq!(vscode.source, ExternalAppKind::VsCode);

    let zed = detect_and_import_external_config(
        None,
        r#"{"language_models":{"ollama":{"api_url":"http://127.0.0.1:11434","available_models":[{"name":"llama3.3:70b"}]}}}"#,
    )
    .expect("auto zed");
    assert_eq!(zed.source, ExternalAppKind::Zed);
    assert_eq!(zed.provider_models.len(), 1);

    let cont = detect_and_import_external_config(
        None,
        r#"{"models":[{"provider":"deepseek","model":"deepseek-chat"}]}"#,
    )
    .expect("auto continue");
    assert_eq!(cont.source, ExternalAppKind::Continue);

    assert!(matches!(
        detect_and_import_external_config(None, r#"{"unrelated": true}"#),
        Err(ProviderError::InvalidConfig(_))
    ));
}

#[test]
fn default_external_config_paths_cover_macos_linux_and_windows_without_disk_io() {
    // Use a guaranteed-nonexistent synthetic home path to prove zero filesystem reads occur.
    let fake_home = Path::new("/nonexistent-shale-test-home-dir");

    for platform in [
        TargetPlatform::MacOs,
        TargetPlatform::Linux,
        TargetPlatform::Windows,
    ] {
        let candidates = external_config_paths_for_platform(platform, fake_home);
        assert_eq!(candidates.len(), 5);
        for app in [
            ExternalAppKind::ClaudeDesktop,
            ExternalAppKind::Cursor,
            ExternalAppKind::VsCode,
            ExternalAppKind::Zed,
            ExternalAppKind::Continue,
        ] {
            let entry = candidates
                .iter()
                .find(|c| c.app == app)
                .expect("candidate present");
            assert_eq!(entry.platform, platform);
            assert!(entry.path.starts_with(fake_home));
            assert!(!entry.description.is_empty());
        }
    }

    let mac = external_config_paths_for_platform(TargetPlatform::MacOs, fake_home);
    assert!(
        mac.iter()
            .find(|c| c.app == ExternalAppKind::ClaudeDesktop)
            .expect("mac claude")
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("Library/Application Support/Claude/claude_desktop_config.json")
    );

    let win = external_config_paths_for_platform(TargetPlatform::Windows, fake_home);
    assert!(
        win.iter()
            .find(|c| c.app == ExternalAppKind::Zed)
            .expect("win zed")
            .path
            .to_string_lossy()
            .replace('\\', "/")
            .contains("AppData")
    );

    // Live platform helper also succeeds without touching disk.
    let current = default_external_config_paths();
    assert_eq!(current.len(), 5);
}

#[test]
fn secret_classifier_distinguishes_credentials_from_benign_env_and_headers() {
    for secret_key in [
        "OPENAI_API_KEY",
        "GITHUB_PERSONAL_ACCESS_TOKEN",
        "SLACK_BOT_TOKEN",
        "DB_PASSWORD",
        "CLIENT_SECRET",
        "AWS_SECRET_ACCESS_KEY",
        "DATABASE_URL",
        "AUTH_HEADER",
        "PRIVATE_KEY_PEM",
        "WEBHOOK_SIGNING",
    ] {
        assert!(
            is_secret_env_key(secret_key),
            "expected `{secret_key}` to be classified as secret"
        );
    }

    for benign_key in [
        "PWD",
        "HOME",
        "PATH",
        "NODE_ENV",
        "RUST_LOG",
        "LOG_LEVEL",
        "PORT",
        "WORKSPACE",
    ] {
        assert!(
            !is_secret_env_key(benign_key),
            "expected `{benign_key}` to be classified as non-secret"
        );
    }

    for secret_val in [
        "sk-proj-1234567890abcdef",
        "ghp_abcdefghijklmnopqrstuvwxyz",
        "xoxb-1234-5678-secret",
        "AIzaSyDemoKeyValue123456789",
        "Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0In0.sig12345",
        "postgres://admin:supersecret@db.internal:5432/app",
    ] {
        assert!(
            looks_like_secret_value(secret_val),
            "expected secret value detection for `{secret_val}`"
        );
    }
    assert!(!looks_like_secret_value("production"));
    assert!(!looks_like_secret_value("http://127.0.0.1:8080"));

    for hdr in ["Authorization", "X-Api-Key", "X-Auth-Token", "Cookie"] {
        assert!(is_secret_header_name(hdr));
    }
    for hdr in ["Accept", "Content-Type", "X-Workspace", "User-Agent"] {
        assert!(!is_secret_header_name(hdr));
    }
}

#[test]
fn config_import_enforces_oversized_input_dos_cap() {
    let huge = " ".repeat(MAX_CONFIG_IMPORT_BYTES + 16);
    assert!(matches!(
        import_claude_desktop_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_cursor_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_vscode_mcp_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_zed_settings_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
    assert!(matches!(
        import_continue_config_json(&huge),
        Err(ProviderError::InvalidConfig(m)) if m.contains("exceeds maximum")
    ));
}

#[test]
fn secret_leak_audit_across_debug_errors_and_converted_configs() {
    let canary_env = "CANARY_ENV_SECRET_991188";
    let canary_hdr = "CANARY_HDR_SECRET_772266";
    let canary_api = "CANARY_API_SECRET_554433";

    let cursor_json = format!(
        r#"{{
            "mcpServers": {{
                "audit-mcp": {{
                    "url": "https://mcp.example.com/sse",
                    "headers": {{ "Authorization": "Bearer {canary_hdr}" }},
                    "env": {{ "API_KEY": "{canary_env}" }}
                }}
            }}
        }}"#
    );
    let mcp_bundle = detect_and_import_external_config(Some(".cursor/mcp.json"), &cursor_json)
        .expect("cursor import");
    let mcp_debug = format!("{mcp_bundle:?}");
    assert!(
        !mcp_debug.contains(canary_env),
        "env secret leaked in Debug"
    );
    assert!(
        !mcp_debug.contains(canary_hdr),
        "hdr secret leaked in Debug"
    );
    assert!(mcp_debug.contains("[REDACTED]"));

    let cont_json = format!(
        r#"{{
            "models": [{{
                "title": "Audit Groq",
                "provider": "groq",
                "model": "llama-3.3-70b-versatile",
                "apiKey": "{canary_api}"
            }}]
        }}"#
    );
    let cont_bundle = detect_and_import_external_config(Some(".continue/config.json"), &cont_json)
        .expect("continue import");
    let cont_debug = format!("{cont_bundle:?}");
    assert!(
        !cont_debug.contains(canary_api),
        "apiKey leaked in ImportedProviderModel Debug"
    );
    let cfg_json = serde_json::to_string(
        &cont_bundle.provider_models[0]
            .to_provider_config()
            .expect("cfg"),
    )
    .expect("serialize cfg");
    assert!(!cfg_json.contains(canary_api));

    // Malformed URL carrying secret credential must not echo the credential in ProviderError.
    let bad_url_json = format!(
        r#"{{"mcpServers":{{"leak":{{"url":"https://user:{canary_hdr}@mcp.example.com/sse"}}}}}}"#
    );
    let err = import_cursor_mcp_json(&bad_url_json).expect_err("userinfo url rejected");
    assert!(!err.to_string().contains(canary_hdr));
}
