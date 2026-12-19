//! Per-application importers for Claude Desktop, Cursor, VS Code, Zed, and Continue configs.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use shale_core::provider::{ProviderKind, SecretKey};

use crate::error::ProviderError;
use crate::http::validate_base_url;
use crate::presets::{find_provider_preset, find_provider_preset_by_url};

use super::security::{
    entry_enabled, has_control_chars, parse_config_root, parse_mcp_entry, parse_string_vec,
    partition_env_map, partition_headers_map, slugify, validate_mcp_url,
};
use super::{
    ExternalAppKind, ImportedMcpServer, ImportedMcpTransport, ImportedProviderModel,
    ZedSettingsImport,
};

// ---------------------------------------------------------------------------
// 1. Claude Desktop (`claude_desktop_config.json`)
// ---------------------------------------------------------------------------

/// Parses a Claude Desktop `claude_desktop_config.json` document (`mcpServers` map)
/// into secret-separated [`ImportedMcpServer`] definitions.
///
/// Secret-looking environment variables (e.g. `GITHUB_PERSONAL_ACCESS_TOKEN`,
/// `OPENAI_API_KEY`, `DATABASE_URL`, or token-shaped values) are moved into
/// [`ImportedMcpServer::secret_env_vars`] as [`SecretKey`]s so callers store
/// them exclusively in the OS keychain.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` map, or invalid server entries.
pub fn import_claude_desktop_mcp_json(
    json_str: &str,
) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("Claude Desktop config", json_str, false)?;
    let Some(servers_val) = root.get("mcpServers") else {
        return Err(ProviderError::InvalidConfig(
            "Claude Desktop config: missing `mcpServers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "Claude Desktop config: `mcpServers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(
            ExternalAppKind::ClaudeDesktop,
            name,
            entry,
            false,
        )?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 2. Cursor (`.cursor/mcp.json`)
// ---------------------------------------------------------------------------

/// Parses a Cursor `.cursor/mcp.json` document (`mcpServers` map) supporting
/// both stdio and HTTP/SSE MCP server definitions.
///
/// Secret environment variables and secret HTTP headers (e.g. `Authorization`,
/// `x-api-key`) are isolated in [`SecretKey`]s.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `mcpServers` object, invalid entries, or unsafe HTTP URLs.
pub fn import_cursor_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("Cursor MCP config", json_str, true)?;
    let Some(servers_val) = root.get("mcpServers") else {
        return Err(ProviderError::InvalidConfig(
            "Cursor MCP config: missing `mcpServers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "Cursor MCP config: `mcpServers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(ExternalAppKind::Cursor, name, entry, true)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 3. VS Code (`.vscode/mcp.json`)
// ---------------------------------------------------------------------------

/// Parses a VS Code `.vscode/mcp.json` document (`servers` map, or nested
/// `mcp.servers` from `settings.json`) supporting stdio and HTTP/SSE servers
/// as well as JSONC comments and trailing commas.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing
/// `servers` map, invalid entries, or unsafe HTTP URLs.
pub fn import_vscode_mcp_json(json_str: &str) -> Result<Vec<ImportedMcpServer>, ProviderError> {
    let root = parse_config_root("VS Code MCP config", json_str, true)?;
    let servers_val = root
        .get("servers")
        .or_else(|| root.get("mcp").and_then(|m| m.get("servers")));
    let Some(servers_val) = servers_val else {
        return Err(ProviderError::InvalidConfig(
            "VS Code MCP config: missing `servers` object".to_owned(),
        ));
    };
    let Some(servers_map) = servers_val.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "VS Code MCP config: `servers` must be a JSON object".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(servers_map.len());
    for (name, entry) in servers_map {
        out.push(parse_mcp_entry(ExternalAppKind::VsCode, name, entry, true)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 4. Zed (`settings.json` — `context_servers` + `language_models`)
// ---------------------------------------------------------------------------

/// Parses a Zed `settings.json` (JSONC) document, extracting both MCP
/// `context_servers` (flat or nested `command` object, plus remote `url`)
/// and `language_models` (`openai_compatible`, `ollama`, `openai`, `anthropic`,
/// `google`).
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON or invalid
/// server/provider definitions.
pub fn import_zed_settings_json(json_str: &str) -> Result<ZedSettingsImport, ProviderError> {
    let root = parse_config_root("Zed settings", json_str, true)?;
    let mut result = ZedSettingsImport::default();

    if let Some(ctx_val) = root.get("context_servers") {
        let Some(ctx_map) = ctx_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `context_servers` must be a JSON object".to_owned(),
            ));
        };
        for (name, entry) in ctx_map {
            result
                .mcp_servers
                .push(parse_zed_context_server(name, entry)?);
        }
    }

    if let Some(lm_val) = root.get("language_models") {
        let Some(lm_map) = lm_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models` must be a JSON object".to_owned(),
            ));
        };
        parse_zed_language_models(lm_map, &mut result.provider_models, &mut result.warnings)?;
    }

    Ok(result)
}

fn parse_zed_context_server(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    let Some(obj) = entry.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: configuration must be a JSON object"
        )));
    };
    let enabled = entry_enabled(obj);
    let mut warnings = Vec::new();

    // Remote HTTP/SSE server
    if let Some(raw_url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let url = validate_mcp_url(name, raw_url)?;
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut warnings)?;
        let (_, secret_env_vars) = partition_env_map(name, obj.get("env"), &mut warnings)?;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Http {
                url,
                headers,
                protocol_hint: obj
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase()),
            },
            enabled,
            secret_env_vars,
            secret_headers,
            warnings,
        });
    }

    // Classic Zed nested shape: { "command": { "path": "...", "args": [...], "env": {...} } }
    if let Some(cmd_obj) = obj.get("command").and_then(Value::as_object) {
        let Some(path) = cmd_obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed context server `{name}`: `command.path` must be a non-empty string"
            )));
        };
        if has_control_chars(path) {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed context server `{name}`: `command.path` must not contain control characters"
            )));
        }
        let args = parse_string_vec(name, "command.args", cmd_obj.get("args"))?;
        let env_source = cmd_obj.get("env").or_else(|| obj.get("env"));
        let (env, secret_env_vars) = partition_env_map(name, env_source, &mut warnings)?;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Stdio {
                command: path.to_owned(),
                args,
                env,
            },
            enabled,
            secret_env_vars,
            secret_headers: BTreeMap::new(),
            warnings,
        });
    }

    // Flat Zed shape: { "command": "npx", "args": [...], "env": {...} }
    parse_mcp_entry(ExternalAppKind::Zed, name, entry, true)
}

fn parse_zed_language_models(
    lm_map: &Map<String, Value>,
    out: &mut Vec<ImportedProviderModel>,
    warnings: &mut Vec<String>,
) -> Result<(), ProviderError> {
    if let Some(compat_val) = lm_map.get("openai_compatible") {
        let Some(compat_map) = compat_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models.openai_compatible` must be an object".to_owned(),
            ));
        };
        for (provider_name, cfg_val) in compat_map {
            let Some(cfg_obj) = cfg_val.as_object() else {
                return Err(ProviderError::InvalidConfig(format!(
                    "Zed language_models.openai_compatible.`{provider_name}` must be an object"
                )));
            };
            extract_zed_provider_models(
                provider_name,
                ProviderKind::OpenAiCompatible,
                cfg_obj,
                out,
                warnings,
            )?;
        }
    }

    for (key, default_kind) in [
        ("ollama", ProviderKind::Ollama),
        ("lmstudio", ProviderKind::LmStudio),
        ("openai", ProviderKind::OpenAi),
        ("anthropic", ProviderKind::Anthropic),
        ("google", ProviderKind::Google),
        ("open_router", ProviderKind::OpenRouter),
        ("openrouter", ProviderKind::OpenRouter),
    ] {
        if let Some(cfg_val) = lm_map.get(key) {
            let Some(cfg_obj) = cfg_val.as_object() else {
                return Err(ProviderError::InvalidConfig(format!(
                    "Zed settings: `language_models.{key}` must be an object"
                )));
            };
            extract_zed_provider_models(key, default_kind, cfg_obj, out, warnings)?;
        }
    }

    Ok(())
}

fn extract_zed_provider_models(
    provider_label: &str,
    fallback_kind: ProviderKind,
    cfg_obj: &Map<String, Value>,
    out: &mut Vec<ImportedProviderModel>,
    top_warnings: &mut Vec<String>,
) -> Result<(), ProviderError> {
    let raw_api_url = cfg_obj
        .get("api_url")
        .or_else(|| cfg_obj.get("base_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let matched_preset = raw_api_url
        .and_then(find_provider_preset_by_url)
        .or_else(|| find_provider_preset(provider_label));

    let provider_kind = matched_preset
        .as_ref()
        .map(|p| p.kind)
        .unwrap_or(fallback_kind);

    let validated_url = if let Some(raw_url) = raw_api_url {
        let checked = validate_base_url(provider_kind, raw_url, false)?;
        Some(checked.url)
    } else if let Some(preset) = &matched_preset {
        Some(preset.base_url.clone())
    } else {
        let def = provider_kind.default_base_url();
        if def.is_empty() {
            None
        } else {
            Some(def.to_owned())
        }
    };

    let api_key = cfg_obj
        .get("api_key")
        .or_else(|| cfg_obj.get("apiKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(SecretKey::new);

    let keychain_account = matched_preset
        .as_ref()
        .map(|p| p.keychain_account.clone())
        .unwrap_or_else(|| {
            if provider_kind == ProviderKind::OpenAiCompatible {
                format!("provider:{}", slugify(provider_label))
            } else {
                provider_kind.default_keychain_account().to_owned()
            }
        });

    let preset_id = matched_preset.as_ref().map(|p| p.id.clone());

    let Some(models_val) = cfg_obj.get("available_models") else {
        // Provider configured without explicit model list — emit one placeholder entry if URL exists.
        if validated_url.is_some() {
            let default_model = matched_preset
                .as_ref()
                .and_then(|p| p.default_models.first().map(|m| m.id.clone()))
                .unwrap_or_default();
            out.push(ImportedProviderModel {
                title: provider_label.to_owned(),
                source: ExternalAppKind::Zed,
                preset_id,
                provider_kind,
                base_url: validated_url,
                model_id: default_model,
                keychain_account,
                api_key,
                warnings: Vec::new(),
            });
        }
        return Ok(());
    };

    let Some(models_arr) = models_val.as_array() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed settings: `{provider_label}.available_models` must be an array"
        )));
    };

    if models_arr.is_empty() {
        top_warnings.push(format!(
            "Zed language model `{provider_label}` had an empty `available_models` array"
        ));
    }

    for item in models_arr {
        let Some(model_obj) = item.as_object() else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed settings: `{provider_label}.available_models` entries must be objects"
            )));
        };
        let Some(model_id) = model_obj
            .get("name")
            .or_else(|| model_obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Zed settings: `{provider_label}.available_models` entry missing non-empty `name`"
            )));
        };
        let display_title = model_obj
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("{provider_label} / {model_id}"),
                ToOwned::to_owned,
            );
        out.push(ImportedProviderModel {
            title: display_title,
            source: ExternalAppKind::Zed,
            preset_id: preset_id.clone(),
            provider_kind,
            base_url: validated_url.clone(),
            model_id: model_id.to_owned(),
            keychain_account: keychain_account.clone(),
            api_key: api_key.clone(),
            warnings: Vec::new(),
        });
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// 5. Continue (`~/.continue/config.json`)
// ---------------------------------------------------------------------------

/// Parses a Continue `~/.continue/config.json` document (`models` array) into
/// Shale provider/model configurations, mapping recognized providers to built-in
/// presets and isolating every `apiKey` inside a [`SecretKey`].
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing `models`
/// array, or invalid model/URL entries.
pub fn import_continue_config_json(
    json_str: &str,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let root = parse_config_root("Continue config", json_str, true)?;
    let Some(models_val) = root.get("models") else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: missing `models` array".to_owned(),
        ));
    };
    let Some(models_arr) = models_val.as_array() else {
        return Err(ProviderError::InvalidConfig(
            "Continue config: `models` must be a JSON array".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(models_arr.len());
    for (idx, item) in models_arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` must be a JSON object"
            )));
        };
        let Some(provider_raw) = obj
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` requires a non-empty `provider` string"
            )));
        };
        let Some(model_id) = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(ProviderError::InvalidConfig(format!(
                "Continue config: `models[{idx}]` requires a non-empty `model` string"
            )));
        };
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| format!("{provider_raw} / {model_id}"), ToOwned::to_owned);

        let api_base_raw = obj
            .get("apiBase")
            .or_else(|| obj.get("api_base"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let api_key = obj
            .get("apiKey")
            .or_else(|| obj.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(SecretKey::new);

        let mut warnings = Vec::new();
        let (provider_kind, preset_id, default_base, keychain_account) =
            resolve_continue_provider(provider_raw, api_base_raw, &mut warnings);

        let base_url = if let Some(custom_url) = api_base_raw {
            let validated = validate_base_url(provider_kind, custom_url, api_key.is_some())?;
            Some(validated.url)
        } else {
            default_base
        };

        out.push(ImportedProviderModel {
            title,
            source: ExternalAppKind::Continue,
            preset_id,
            provider_kind,
            base_url,
            model_id: model_id.to_owned(),
            keychain_account,
            api_key,
            warnings,
        });
    }

    Ok(out)
}

fn resolve_continue_provider(
    provider_raw: &str,
    api_base: Option<&str>,
    warnings: &mut Vec<String>,
) -> (ProviderKind, Option<String>, Option<String>, String) {
    let norm = provider_raw.trim().to_ascii_lowercase();

    // If a custom `apiBase` matches a curated preset (e.g. provider="openai" + apiBase="https://api.deepseek.com/v1"),
    // prefer that preset so pricing, docs, and keychain slots line up.
    if let Some(preset) = api_base.and_then(find_provider_preset_by_url) {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    // Native Shale providers first.
    match norm.as_str() {
        "openai" => {
            return (
                ProviderKind::OpenAi,
                None,
                Some(ProviderKind::OpenAi.default_base_url().to_owned()),
                ProviderKind::OpenAi.default_keychain_account().to_owned(),
            );
        }
        "anthropic" => {
            return (
                ProviderKind::Anthropic,
                None,
                Some(ProviderKind::Anthropic.default_base_url().to_owned()),
                ProviderKind::Anthropic
                    .default_keychain_account()
                    .to_owned(),
            );
        }
        "gemini" | "google" | "google-studio" => {
            return (
                ProviderKind::Google,
                None,
                Some(ProviderKind::Google.default_base_url().to_owned()),
                ProviderKind::Google.default_keychain_account().to_owned(),
            );
        }
        "openrouter" | "open-router" => {
            return (
                ProviderKind::OpenRouter,
                None,
                Some(ProviderKind::OpenRouter.default_base_url().to_owned()),
                ProviderKind::OpenRouter
                    .default_keychain_account()
                    .to_owned(),
            );
        }
        _ => {}
    }

    // Check Shale's expanded preset registry (Groq, DeepSeek, Ollama, LM Studio, vLLM, Azure, etc.).
    if let Some(preset) = find_provider_preset(&norm) {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    // Continue-specific aliases.
    let alias_preset = match norm.as_str() {
        "llama.cpp" | "llamafile" => find_provider_preset("llamacpp"),
        "huggingface-inference-api" | "huggingface-tgi" => find_provider_preset("huggingface"),
        "nvidia" => find_provider_preset("nvidia-nim"),
        "azure" => find_provider_preset("azure-openai"),
        _ => None,
    };
    if let Some(preset) = alias_preset {
        return (
            preset.kind,
            Some(preset.id),
            Some(preset.base_url),
            preset.keychain_account,
        );
    }

    warnings.push(format!(
        "unrecognized Continue provider `{provider_raw}`; imported as OpenAI-compatible"
    ));
    (
        ProviderKind::OpenAiCompatible,
        None,
        None,
        format!("provider:{}", slugify(provider_raw)),
    )
}
