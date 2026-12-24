//! Importer for the YAML and JSON settings of Continue.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use shale_core::events::ExternalAppKind;
use shale_core::provider::ProviderKind;

use crate::error::ProviderError;
use crate::presets::{find_provider_preset, find_provider_preset_by_url};

use super::endpoints::{
    keychain_account_for_endpoint, require_real_base_url, validate_imported_base_url,
};
use super::mcp_entry::{
    entry_error_message, nothing_importable_error, parse_config_root, parse_json_or_yaml_root,
    parse_mcp_entry,
};
use super::security::{contains_placeholder, import_api_key};
use super::{ContinueConfigImport, ImportedMcpServer, ImportedProviderModel};

/// Most models, and most MCP servers, accepted from one Continue file. Every entry costs
/// keychain and database writes and can add a warning, so a hostile file needs a limit.
const MAX_CONTINUE_ENTRIES: usize = 500;

/// Longest model or server name taken from a Continue file, in characters.
const MAX_CONTINUE_NAME_CHARS: usize = 120;

// ---------------------------------------------------------------------------
// 5. Continue (`~/.continue/config.yaml` and the deprecated `config.json`)
// ---------------------------------------------------------------------------

/// Parses a Continue configuration file, in the current YAML format or the
/// deprecated `config.json` format, importing both models and MCP servers.
///
/// MCP servers are read from `mcpServers` and from the legacy
/// `experimental.modelContextProtocolServers` array.
///
/// Continue template references such as `${{ secrets.NAME }}` are unresolved placeholders
/// like any other `${...}`: a key, env var or header that holds one is left unset with a
/// warning.
///
/// Models and servers that cannot be imported are skipped with one warning each in
/// [`ContinueConfigImport::warnings`]. Imported servers are never enabled: the user turns
/// them on after checking what they run.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed input, when the file holds
/// nothing that can be imported, or when it lists more than 500 models or MCP servers.
pub fn import_continue_config(config_text: &str) -> Result<ContinueConfigImport, ProviderError> {
    let root = parse_json_or_yaml_root("Continue config", config_text)?;
    let mut result = ContinueConfigImport::default();
    let mut skipped = Vec::new();

    let entry_count = |entries: Option<&Value>| match entries {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(map)) => map.len(),
        _ => 0,
    };
    let server_count =
        entry_count(root.get("mcpServers")) + entry_count(legacy_continue_mcp_servers(&root));
    if entry_count(root.get("models")).max(server_count) > MAX_CONTINUE_ENTRIES {
        return Err(ProviderError::InvalidConfig(format!(
            "Continue config: more than {MAX_CONTINUE_ENTRIES} models or MCP servers in one file"
        )));
    }

    // An empty YAML key (`models:`) parses as null and means "not set".
    if let Some(models) = root.get("models").filter(|v| !v.is_null()) {
        if let Some(models) = models.as_array() {
            result.provider_models = parse_continue_models(models, &mut skipped);
        } else {
            skipped.push("`models` must be an array".to_owned());
        }
    }
    if let Some(servers) = root.get("mcpServers").filter(|v| !v.is_null()) {
        parse_continue_mcp_servers("mcpServers", servers, &mut result.mcp_servers, &mut skipped);
    }
    if let Some(servers) = legacy_continue_mcp_servers(&root) {
        parse_continue_mcp_servers(
            "experimental.modelContextProtocolServers",
            servers,
            &mut result.mcp_servers,
            &mut skipped,
        );
    }
    make_mcp_ids_unique(&mut result.mcp_servers);

    if result.provider_models.is_empty() && result.mcp_servers.is_empty() {
        if skipped.is_empty() {
            skipped.push("The file has no `models` or `mcpServers` entries".to_owned());
        }
        return Err(nothing_importable_error("Continue config", &skipped));
    }
    result.warnings = skipped;
    Ok(result)
}

/// Parses only the `models` array of a deprecated Continue `config.json`, mapping
/// recognized providers to built-in presets and isolating every `apiKey` inside a
/// [`SecretKey`]. An `apiKey` that is an unresolved placeholder is left out, with a warning
/// on the model. Use [`import_continue_config`] to import MCP servers as well.
///
/// Models that cannot be imported are skipped. Use [`detect_and_import_external_config`]
/// to also receive one warning per skipped model.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] on malformed JSON, missing `models`
/// array, or if no model could be imported.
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
    let mut skipped = Vec::new();
    let models = parse_continue_models(models_arr, &mut skipped);
    if models.is_empty() && !skipped.is_empty() {
        return Err(nothing_importable_error("Continue config", &skipped));
    }
    Ok(models)
}

pub(super) fn legacy_continue_mcp_servers(root: &Map<String, Value>) -> Option<&Value> {
    root.get("experimental")
        .and_then(|experimental| experimental.get("modelContextProtocolServers"))
        .filter(|servers| !servers.is_null())
}

/// Parses every server independently and adds one message to `skipped` per server that
/// cannot be imported.
fn parse_continue_mcp_servers(
    field: &str,
    servers: &Value,
    imported: &mut Vec<ImportedMcpServer>,
    skipped: &mut Vec<String>,
) {
    let entries: Vec<(Option<&str>, &Value)> = match servers {
        Value::Array(items) => items
            .iter()
            .map(|item| (item.get("name").and_then(Value::as_str), item))
            .collect(),
        // `.continue/mcpServers/` also accepts JSON files copied from Claude
        // Desktop or Cursor, where servers are keyed by name.
        Value::Object(map) => map
            .iter()
            .map(|(name, entry)| (Some(name.as_str()), entry))
            .collect(),
        _ => {
            skipped.push(format!("`{field}` must be an array"));
            return;
        }
    };

    for (idx, (name, entry)) in entries.into_iter().enumerate() {
        if entry.get("uses").is_some() {
            skipped.push(format!("Skipped `{field}[{idx}]`: {HUB_BLOCK_REASON}"));
            continue;
        }
        // Legacy entries have no name.
        let name = name
            .and_then(continue_display_name)
            .unwrap_or_else(|| format!("Continue MCP {}", idx + 1));
        match parse_continue_mcp_entry(&name, entry) {
            Ok(server) => imported.push(server),
            Err(err) => skipped.push(format!("Skipped {}", entry_error_message(err))),
        }
    }
}

/// Makes a name from the file fit for storing and showing. Returns `None` if nothing usable
/// is left, or if the name is an unresolved placeholder.
fn continue_display_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || contains_placeholder(raw) {
        return None;
    }
    let name = raw
        .chars()
        .take(MAX_CONTINUE_NAME_CHARS)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    Some(name)
}

/// Returns `true` if `value` contains a Continue template such as `${{ secrets.NAME }}`.
fn has_continue_template(value: &str) -> bool {
    value.contains("${{")
}

/// Array entries may repeat a name, and servers are stored by ID, so a repeated ID would
/// look like an attempt to replace the earlier server.
fn make_mcp_ids_unique(servers: &mut [ImportedMcpServer]) {
    let mut taken = HashSet::new();
    // Remembering the next suffix for each ID keeps this linear.
    let mut next_suffix: HashMap<String, usize> = HashMap::new();
    for server in servers {
        if taken.insert(server.id.clone()) {
            continue;
        }
        let suffix = next_suffix.entry(server.id.clone()).or_insert(2);
        loop {
            let candidate = format!("{}-{suffix}", server.id);
            *suffix += 1;
            if taken.insert(candidate.clone()) {
                server.id = candidate;
                break;
            }
        }
    }
}

/// Converts one Continue MCP entry to the shape shared by the other importers
/// and parses it with [`parse_mcp_entry`].
fn parse_continue_mcp_entry(name: &str, entry: &Value) -> Result<ImportedMcpServer, ProviderError> {
    // Legacy entries nest every field under `transport`.
    let source = match entry.get("transport") {
        Some(transport @ Value::Object(_)) => transport,
        _ => entry,
    };
    let Some(source) = source.as_object() else {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{name}`: configuration must be an object"
        )));
    };
    let mut fields = source.clone();
    // An empty YAML key (`env:`) parses as null and means "not set".
    fields.retain(|_, value| !value.is_null());
    if fields.contains_key("url") {
        merge_continue_http_auth(&mut fields);
    }
    // Only Continue expands its templates, so unlike `${NAME}` no shell could make sense of
    // one, and arguments are no place for a secret.
    let command_line = fields.get("command").into_iter().chain(
        fields
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten(),
    );
    if command_line
        .filter_map(Value::as_str)
        .any(has_continue_template)
    {
        return Err(ProviderError::InvalidConfig(format!(
            "MCP server `{name}`: `command` or `args` contain a Continue template, which Shale cannot resolve; add this server in Shale settings, with secrets only in env vars"
        )));
    }
    let mut server = parse_mcp_entry(
        ExternalAppKind::Continue,
        name,
        &Value::Object(fields),
        true,
    )?;
    // An enabled server starts at the next launch, and `.continue/mcpServers/` files are
    // part of cloned repositories. The user decides whether to run one.
    server.enabled = false;
    Ok(server)
}

/// Folds Continue's `requestOptions.headers` and `apiKey` into `headers`, with
/// `apiKey` sent as a bearer token and taking precedence, as Continue does.
///
/// Placeholders are copied as they are: [`partition_headers_map`] leaves them unset.
fn merge_continue_http_auth(fields: &mut Map<String, Value>) {
    let request_headers = fields
        .get("requestOptions")
        .and_then(|options| options.get("headers"))
        .and_then(Value::as_object)
        .cloned();
    let api_key = fields
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(ToOwned::to_owned);
    if request_headers.is_none() && api_key.is_none() {
        return;
    }

    let headers = fields
        .entry("headers")
        .or_insert_with(|| Value::Object(Map::new()));
    // A malformed `headers` value is reported by `parse_mcp_entry`.
    let Some(headers) = headers.as_object_mut() else {
        return;
    };
    for (header, value) in request_headers.into_iter().flatten() {
        headers.entry(header).or_insert(value);
    }
    if let Some(key) = api_key {
        headers.retain(|header, _| !header.trim().eq_ignore_ascii_case("authorization"));
        headers.insert(
            "Authorization".to_owned(),
            Value::String(format!("Bearer {key}")),
        );
    }
}

/// Why a `uses: owner/block` entry is skipped.
const HUB_BLOCK_REASON: &str = "it refers to a Continue Hub block, which Shale cannot resolve";

/// Parses every model independently and adds one message to `skipped` per model that
/// cannot be imported.
fn parse_continue_models(
    models: &[Value],
    skipped: &mut Vec<String>,
) -> Vec<ImportedProviderModel> {
    let mut imported = Vec::with_capacity(models.len());
    for (idx, item) in models.iter().enumerate() {
        match parse_continue_model(item) {
            Ok(model) => imported.push(model),
            Err(err) => skipped.push(format!(
                "Skipped Continue model `models[{idx}]`: {}",
                entry_error_message(err)
            )),
        }
    }
    imported
}

fn parse_continue_model(item: &Value) -> Result<ImportedProviderModel, ProviderError> {
    let Some(obj) = item.as_object() else {
        return Err(ProviderError::InvalidConfig(
            "must be a JSON object".to_owned(),
        ));
    };
    if obj.contains_key("uses") {
        return Err(ProviderError::InvalidConfig(HUB_BLOCK_REASON.to_owned()));
    }
    let non_empty_string = |field: &str| {
        obj.get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let required_string = |field: &str| {
        let problem = match non_empty_string(field) {
            None => format!("requires a non-empty `{field}` string"),
            Some(value) if contains_placeholder(value) => {
                format!("`{field}` is an unresolved placeholder")
            }
            Some(value) if value.chars().count() > MAX_CONTINUE_NAME_CHARS => {
                format!("`{field}` is too long")
            }
            Some(value) => return Ok(value),
        };
        Err(ProviderError::InvalidConfig(problem))
    };
    // `config.yaml` also lists embedding, reranking and autocomplete models. Without `roles`,
    // Continue uses a model for chat.
    let is_chat_model = obj
        .get("roles")
        .and_then(Value::as_array)
        .is_none_or(|roles| roles.iter().any(|role| role == "chat"));
    if !is_chat_model {
        return Err(ProviderError::InvalidConfig(
            "its `roles` do not include `chat`, the only role that Shale uses".to_owned(),
        ));
    }
    let provider_raw = required_string("provider")?;
    let model_id = required_string("model")?;
    // `config.yaml` calls the label `name`; `config.json` calls it `title`.
    let title = non_empty_string("title")
        .or_else(|| non_empty_string("name"))
        .and_then(continue_display_name)
        .unwrap_or_else(|| format!("{provider_raw} / {model_id}"));
    let api_base = ["apiBase", "api_base"]
        .into_iter()
        .filter_map(|field| obj.get(field))
        .find(|value| !value.is_null());
    let api_base_raw = match api_base {
        None => None,
        Some(Value::String(url)) => Some(url.trim()).filter(|url| !url.is_empty()),
        // Treating it as absent would send the key and the chats to the public address.
        Some(_) => {
            return Err(ProviderError::InvalidConfig(
                "`apiBase` must be a string".to_owned(),
            ));
        }
    };

    let mut warnings = Vec::new();
    let (provider_kind, preset_id, built_in) =
        resolve_continue_provider(provider_raw, api_base_raw, &mut warnings);

    let base_url = match (api_base_raw, &built_in) {
        (Some(custom_url), _) => validate_imported_base_url(provider_kind, custom_url)?,
        (None, Some((_, default_url))) => {
            let preset = preset_id.as_deref().and_then(find_provider_preset);
            require_real_base_url(preset.as_ref(), "apiBase")?;
            default_url.clone()
        }
        (None, None) => {
            return Err(ProviderError::InvalidConfig(format!(
                "unrecognized provider `{provider_raw}` has no `apiBase`; add this provider in Shale settings with its URL"
            )));
        }
    };
    let keychain_account = keychain_account_for_endpoint(
        provider_kind,
        built_in
            .as_ref()
            .map(|(account, url)| (account.as_str(), url.as_str())),
        &base_url,
    );
    let api_key = import_api_key(
        obj,
        ["apiKey", "api_key"],
        provider_kind,
        &keychain_account,
        &base_url,
        &mut warnings,
    );

    Ok(ImportedProviderModel {
        title,
        source: ExternalAppKind::Continue,
        preset_id,
        provider_kind,
        base_url: Some(base_url),
        model_id: model_id.to_owned(),
        keychain_account,
        api_key,
        warnings,
    })
}

/// Maps a Continue provider name to a kind, a preset ID, and the keychain account and base
/// URL of the matching built-in provider (`None` for an unrecognized provider).
fn resolve_continue_provider(
    provider_raw: &str,
    api_base: Option<&str>,
    warnings: &mut Vec<String>,
) -> (ProviderKind, Option<String>, Option<(String, String)>) {
    let norm = provider_raw.trim().to_ascii_lowercase();

    // If a custom `apiBase` matches a curated preset (e.g. provider="openai" + apiBase="https://api.deepseek.com/v1"),
    // prefer that preset so pricing, docs, and keychain slots line up.
    if let Some(preset) = api_base.and_then(find_provider_preset_by_url) {
        return (
            preset.kind,
            Some(preset.id),
            Some((preset.keychain_account, preset.base_url)),
        );
    }

    // Native Shale providers first.
    let native_kind = match norm.as_str() {
        "openai" => Some(ProviderKind::OpenAi),
        "anthropic" => Some(ProviderKind::Anthropic),
        "gemini" | "google" | "google-studio" => Some(ProviderKind::Google),
        "openrouter" | "open-router" => Some(ProviderKind::OpenRouter),
        _ => None,
    };
    if let Some(kind) = native_kind {
        let built_in = (
            kind.default_keychain_account().to_owned(),
            kind.default_base_url().to_owned(),
        );
        return (kind, None, Some(built_in));
    }

    // Check Shale's expanded preset registry (Groq, DeepSeek, Ollama, LM Studio, vLLM, Azure, etc.).
    if let Some(preset) = find_provider_preset(&norm) {
        return (
            preset.kind,
            Some(preset.id),
            Some((preset.keychain_account, preset.base_url)),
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
            Some((preset.keychain_account, preset.base_url)),
        );
    }

    warnings.push(format!(
        "unrecognized Continue provider `{provider_raw}`; imported as OpenAI-compatible"
    ));
    (ProviderKind::OpenAiCompatible, None, None)
}
