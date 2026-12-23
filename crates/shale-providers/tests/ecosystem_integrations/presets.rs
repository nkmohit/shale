use super::*;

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
            == Some(true)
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
