//! Importer for the settings of Zed.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use shale_core::events::ExternalAppKind;
use shale_core::provider::ProviderKind;
use shale_net::has_control_chars;

use crate::error::ProviderError;
use crate::presets::{find_provider_preset, find_provider_preset_by_url};

use super::endpoints::{
    keychain_account_for_endpoint, require_real_base_url, validate_imported_base_url,
    validate_mcp_url,
};
use super::mcp_entry::{
    entry_enabled, entry_error_message, explicit_transport_type, launch_command_is_resolved,
    nothing_importable_error, parse_config_root, parse_mcp_entry, parse_server_map,
    parse_string_vec, remote_transport_is_supported, slugify, warn_unsupported_fields,
};
use super::security::{
    import_api_key, partition_args, partition_env_map, partition_headers_map, partition_url,
};
use super::{ImportedMcpServer, ImportedMcpTransport, ImportedProviderModel, ZedSettingsImport};

// ---------------------------------------------------------------------------
// 4. Zed (`settings.json` — `context_servers` + `language_models`)
// ---------------------------------------------------------------------------

/// Parses a Zed `settings.json` (JSONC) document, extracting both MCP
/// `context_servers` (flat or nested `command` object, plus remote `url`)
/// and `language_models` (`openai_compatible`, `ollama`, `openai`, `anthropic`,
/// `google`).
///
/// Servers and providers that cannot be imported are skipped with one warning each in
/// [`ZedSettingsImport::warnings`].
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, or if the file defines
/// servers or providers and none of them could be imported.
pub fn import_zed_settings_json(json_str: &str) -> Result<ZedSettingsImport, ProviderError> {
    let root = parse_config_root("Zed settings", json_str, true)?;
    let mut result = ZedSettingsImport::default();
    let mut skipped = Vec::new();

    if let Some(ctx_val) = root.get("context_servers") {
        let Some(ctx_map) = ctx_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `context_servers` must be a JSON object".to_owned(),
            ));
        };
        result.mcp_servers = parse_server_map(ctx_map, &mut skipped, parse_zed_context_server);
    }

    if let Some(lm_val) = root.get("language_models") {
        let Some(lm_map) = lm_val.as_object() else {
            return Err(ProviderError::InvalidConfig(
                "Zed settings: `language_models` must be a JSON object".to_owned(),
            ));
        };
        parse_zed_language_models(lm_map, &mut result, &mut skipped);
    }

    if result.mcp_servers.is_empty() && result.provider_models.is_empty() && !skipped.is_empty() {
        return Err(nothing_importable_error("Zed settings", &skipped));
    }
    result.warnings.extend(skipped);

    Ok(result)
}

fn parse_zed_context_server(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    let Some(obj) = entry.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: configuration must be a JSON object"
        )));
    };
    // Zed stores extension-installed servers as `{ "enabled": ..., "settings": {...} }`. The
    // launch command lives inside the extension, so there is nothing Shale could run.
    if (obj.contains_key("settings")
        || obj.get("source").and_then(Value::as_str) == Some("extension"))
        && !obj.contains_key("command")
        && !obj.contains_key("url")
    {
        return Err(ProviderError::InvalidConfig(format!(
            "Zed context server `{name}`: extension server, not importable"
        )));
    }
    let enabled = entry_enabled(obj);
    let mut unset_names = Vec::new();
    let mut warnings = Vec::new();

    // Remote HTTP/SSE server
    if let Some(raw_url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (url, secret_url) = partition_url(validate_mcp_url(name, raw_url)?);
        let (headers, secret_headers) =
            partition_headers_map(name, obj.get("headers"), &mut unset_names, &mut warnings)?;
        let (_, secret_env_vars) =
            partition_env_map(name, obj.get("env"), &mut unset_names, &mut warnings)?;
        let protocol_hint = explicit_transport_type(obj);
        let enabled =
            remote_transport_is_supported(protocol_hint.as_deref(), &mut warnings) && enabled;
        return Ok(ImportedMcpServer {
            id: slugify(name),
            name: name.to_owned(),
            source: ExternalAppKind::Zed,
            transport: ImportedMcpTransport::Http {
                url,
                headers,
                protocol_hint,
            },
            enabled,
            secret_env_vars,
            secret_headers,
            secret_args: BTreeMap::new(),
            secret_url,
            unset_names,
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
        let (env, secret_env_vars) =
            partition_env_map(name, env_source, &mut unset_names, &mut warnings)?;
        warn_unsupported_fields(obj, &mut warnings);
        let enabled = launch_command_is_resolved(path, &args, env_source, &mut warnings) && enabled;
        let (args, secret_args) = partition_args(args, &mut warnings);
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
            secret_args,
            secret_url: None,
            unset_names,
            warnings,
        });
    }

    // Flat Zed shape: { "command": "npx", "args": [...], "env": {...} }
    parse_mcp_entry(ExternalAppKind::Zed, name, entry, true)
}

fn parse_zed_language_models(
    lm_map: &Map<String, Value>,
    result: &mut ZedSettingsImport,
    skipped: &mut Vec<String>,
) {
    let mut import_provider = |label: &str, fallback_kind: ProviderKind, cfg_val: &Value| {
        let parsed = cfg_val
            .as_object()
            .ok_or_else(|| ProviderError::InvalidConfig("must be a JSON object".to_owned()))
            .and_then(|cfg_obj| {
                extract_zed_provider_models(label, fallback_kind, cfg_obj, &mut result.warnings)
            });
        match parsed {
            Ok(models) => result.provider_models.extend(models),
            Err(err) => skipped.push(format!(
                "Skipped Zed language model provider `{label}`: {}",
                entry_error_message(err)
            )),
        }
    };

    if let Some(compat_val) = lm_map.get("openai_compatible") {
        if let Some(compat_map) = compat_val.as_object() {
            for (provider_name, cfg_val) in compat_map {
                import_provider(provider_name, ProviderKind::OpenAiCompatible, cfg_val);
            }
        } else {
            import_provider(
                "openai_compatible",
                ProviderKind::OpenAiCompatible,
                compat_val,
            );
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
            import_provider(key, default_kind, cfg_val);
        }
    }
}

fn extract_zed_provider_models(
    provider_label: &str,
    fallback_kind: ProviderKind,
    cfg_obj: &Map<String, Value>,
    top_warnings: &mut Vec<String>,
) -> Result<Vec<ImportedProviderModel>, ProviderError> {
    let mut out = Vec::new();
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
        validate_imported_base_url(provider_kind, raw_url)?
    } else if let Some(preset) = &matched_preset {
        require_real_base_url(Some(preset), "api_url")?;
        preset.base_url.clone()
    } else {
        let def = provider_kind.default_base_url();
        if def.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "requires a non-empty `api_url`".to_owned(),
            ));
        }
        def.to_owned()
    };

    let built_in = match &matched_preset {
        Some(preset) => (preset.keychain_account.as_str(), preset.base_url.as_str()),
        None => (
            provider_kind.default_keychain_account(),
            provider_kind.default_base_url(),
        ),
    };
    let keychain_account =
        keychain_account_for_endpoint(provider_kind, Some(built_in), &validated_url);

    let mut key_warnings = Vec::new();
    let api_key = import_api_key(
        cfg_obj,
        ["api_key", "apiKey"],
        provider_kind,
        &keychain_account,
        &validated_url,
        &mut key_warnings,
    );
    top_warnings.extend(
        key_warnings
            .into_iter()
            .map(|warning| format!("Zed language model provider `{provider_label}`: {warning}")),
    );

    let preset_id = matched_preset.as_ref().map(|p| p.id.clone());

    let Some(models_val) = cfg_obj.get("available_models") else {
        // Provider configured without explicit model list: emit one placeholder entry.
        let default_model = matched_preset
            .as_ref()
            .and_then(|p| p.default_models.first().map(|m| m.id.clone()))
            .unwrap_or_default();
        out.push(ImportedProviderModel {
            title: provider_label.to_owned(),
            source: ExternalAppKind::Zed,
            preset_id,
            provider_kind,
            base_url: Some(validated_url),
            model_id: default_model,
            keychain_account,
            api_key,
            warnings: Vec::new(),
        });
        return Ok(out);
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
            base_url: Some(validated_url.clone()),
            model_id: model_id.to_owned(),
            keychain_account: keychain_account.clone(),
            api_key: api_key.clone(),
            warnings: Vec::new(),
        });
    }

    Ok(out)
}
