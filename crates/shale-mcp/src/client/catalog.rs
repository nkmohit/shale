//! Loads and checks the lists of tools, prompts and resources.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use shale_core::{McpToolAnnotations, McpToolSpec};

use crate::context::{CatalogEntry, parse_prompt, parse_resource, parse_resource_template};
use crate::error::{McpError, McpResult};
use crate::jsonrpc::{MAX_JSON_DEPTH, codes, exceeds_json_depth};
use crate::mirror::{ToolHeaderBindings, tool_header_bindings};
use crate::output::truncate_utf8;
use crate::transport::TransportBinding;

use super::{
    CATALOG_BUSY, ClientState, MAX_CATALOG_ENTRIES, MAX_CURSOR_BYTES, MAX_LIST_PAGES,
    MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_NAME_BYTES, MAX_TOOL_SCHEMA_BYTES, MAX_TOOL_TITLE_BYTES,
    MAX_TOOLS, MAX_TOTAL_TOOL_METADATA_BYTES, McpClient, lock,
};

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && !name.trim().is_empty()
        && !name.chars().any(char::is_control)
}

/// Characters that paint nothing or reorder surrounding text.
fn is_invisible_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Reduces a server-provided title to one short line of visible text, or `None`
/// when nothing is left.
fn sanitize_title(raw: &str) -> Option<String> {
    let mut title = String::new();
    for ch in raw.chars() {
        if is_invisible_or_bidi(ch) {
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            // Collapse runs, so padding cannot push text out of view.
            if !title.is_empty() && !title.ends_with(' ') {
                title.push(' ');
            }
            continue;
        }
        if title.len() + ch.len_utf8() > MAX_TOOL_TITLE_BYTES {
            break;
        }
        title.push(ch);
    }
    let title = title.trim_end();
    (!title.is_empty()).then(|| title.to_owned())
}

/// Reads `annotations`, ignoring unknown keys and values of the wrong type.
/// Returns `None` when nothing usable remains.
pub(super) fn parse_annotations(raw: &Value) -> Option<McpToolAnnotations> {
    let hint = |key: &str| raw.get(key).and_then(Value::as_bool);
    let annotations = McpToolAnnotations {
        title: raw
            .get("title")
            .and_then(Value::as_str)
            .and_then(sanitize_title),
        read_only_hint: hint("readOnlyHint"),
        destructive_hint: hint("destructiveHint"),
        idempotent_hint: hint("idempotentHint"),
        open_world_hint: hint("openWorldHint"),
    };
    (annotations != McpToolAnnotations::default()).then_some(annotations)
}

impl McpClient {
    /// Re-lists prompts and resources once if the session was replaced since they
    /// were listed, because the server may have been redeployed.
    ///
    /// A session that a refresh of these lists replaced itself does not count. A
    /// server that answers every list with `404` would otherwise be asked without end.
    pub(super) fn refresh_replaced_catalog(&self) {
        let listed = self.catalog_generation.load(Ordering::Acquire);
        let current = self.session_generation.load(Ordering::Acquire);
        if listed != CATALOG_BUSY
            && listed != current
            && self
                .catalog_generation
                .compare_exchange(listed, current, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.request_catalog_refresh(true, true);
        }
    }

    /// Refreshes the tools in the background. Servers without tools are only
    /// asked whether they still answer.
    pub(super) async fn refresh_in_background(&self) -> McpResult<()> {
        if lock(&self.state).supports_tools {
            return self.refresh_tools().await.map(drop);
        }
        // Modern revisions have no `ping`.
        let method = if self.modern_version().is_some() {
            "server/discover"
        } else {
            "ping"
        };
        self.request(method, None, self.options.list_timeout, None)
            .await?;
        // There is no list that could be out of date.
        self.tools_generation.store(
            self.session_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.note_reachable();
        Ok(())
    }

    /// Whether the cached tool list predates the current session.
    pub(super) fn tools_are_stale(&self) -> bool {
        self.tools_generation.load(Ordering::Acquire)
            != self.session_generation.load(Ordering::Acquire)
    }

    /// Lists every tool, following pagination, and replaces the cached list.
    pub async fn refresh_tools(&self) -> McpResult<Vec<McpToolSpec>> {
        let mut tools: Vec<McpToolSpec> = Vec::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut total_metadata_bytes: usize = 0;
        // Index in `tools` and size of every output schema kept so far. They only
        // use what the tools themselves leave of the total limit.
        let mut kept_output_schemas: Vec<(usize, usize)> = Vec::new();
        let mut output_schema_bytes: usize = 0;
        let mut header_bindings = ToolHeaderBindings::new();
        let mut cursor: Option<String> = None;
        // Oldest session any page came from. A list that spans two sessions
        // counts as stale and is fetched again.
        let mut listed_generation = u64::MAX;
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let (result, generation) = self
                .request_with_generation(
                    "tools/list",
                    Some(params.unwrap_or_else(|| json!({}))),
                    self.options.list_timeout,
                    None,
                )
                .await?;
            listed_generation = listed_generation.min(generation);
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| McpError::Protocol("tools/list result has no `tools`".into()))?;
            let mut cap_reached = false;
            for raw in page {
                let Some(name) = raw.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !is_valid_tool_name(name) {
                    tracing::warn!(
                        server = %self.server_id,
                        "skipping mcp tool with empty, oversized, or control-character name"
                    );
                    continue;
                }
                if seen_names.contains(name) {
                    tracing::debug!(
                        server = %self.server_id,
                        tool = %name,
                        "skipping duplicate mcp tool name"
                    );
                    continue;
                }
                let raw_desc = raw.get("description").and_then(Value::as_str).unwrap_or("");
                let description = truncate_utf8(raw_desc, MAX_TOOL_DESCRIPTION_BYTES);
                let input_schema = raw
                    .get("inputSchema")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                if exceeds_json_depth(&input_schema, MAX_JSON_DEPTH) {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %name,
                        "skipping mcp tool with excessively nested inputSchema"
                    );
                    continue;
                }
                let schema_bytes =
                    serde_json::to_vec(&input_schema).map_or(usize::MAX, |bytes| bytes.len());
                if schema_bytes > MAX_TOOL_SCHEMA_BYTES {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %name,
                        bytes = schema_bytes,
                        limit = MAX_TOOL_SCHEMA_BYTES,
                        "skipping mcp tool with oversized inputSchema"
                    );
                    continue;
                }
                let title = raw
                    .get("title")
                    .and_then(Value::as_str)
                    .and_then(sanitize_title);
                let annotations = raw.get("annotations").and_then(parse_annotations);
                // Unlike `inputSchema`, a tool stays usable without its output
                // schema, so an unacceptable one is dropped on its own.
                let output_schema =
                    raw.get("outputSchema")
                        .filter(|v| v.is_object())
                        .and_then(|schema| {
                            let bytes = if exceeds_json_depth(schema, MAX_JSON_DEPTH) {
                                usize::MAX
                            } else {
                                serde_json::to_vec(schema).map_or(usize::MAX, |bytes| bytes.len())
                            };
                            if bytes > MAX_TOOL_SCHEMA_BYTES {
                                tracing::warn!(
                                    server = %self.server_id,
                                    tool = %name,
                                    limit = MAX_TOOL_SCHEMA_BYTES,
                                    "ignoring oversized or excessively nested mcp outputSchema; \
                                     structured results of this tool are not validated"
                                );
                                return None;
                            }
                            Some((schema.clone(), bytes))
                        });
                let title_bytes = title.as_ref().map_or(0, String::len)
                    + annotations
                        .as_ref()
                        .and_then(|a| a.title.as_ref())
                        .map_or(0, String::len);
                let entry_bytes = name
                    .len()
                    .saturating_add(description.len())
                    .saturating_add(schema_bytes)
                    .saturating_add(title_bytes);
                if total_metadata_bytes.saturating_add(entry_bytes) > MAX_TOTAL_TOOL_METADATA_BYTES
                {
                    tracing::warn!(
                        server = %self.server_id,
                        limit = MAX_TOTAL_TOOL_METADATA_BYTES,
                        "mcp tools/list reached aggregate metadata byte cap; truncating list"
                    );
                    cap_reached = true;
                    break;
                }
                if self.transport.binding() == TransportBinding::StreamableHttp
                    && self.modern_version().is_some()
                {
                    match tool_header_bindings(&input_schema) {
                        Ok(bindings) if bindings.is_empty() => {}
                        Ok(bindings) => {
                            header_bindings.insert(name.to_owned(), bindings);
                        }
                        Err(reason) => {
                            tracing::warn!(
                                server = %self.server_id,
                                tool = %name,
                                reason = %reason,
                                "skipping mcp tool with an invalid header annotation"
                            );
                            continue;
                        }
                    }
                }
                seen_names.insert(name.to_owned());
                total_metadata_bytes = total_metadata_bytes.saturating_add(entry_bytes);
                if let Some((_, bytes)) = &output_schema {
                    kept_output_schemas.push((tools.len(), *bytes));
                    output_schema_bytes = output_schema_bytes.saturating_add(*bytes);
                }
                tools.push(McpToolSpec {
                    server_id: self.server_id.clone(),
                    name: name.to_owned(),
                    description,
                    input_schema,
                    title,
                    annotations,
                    output_schema: output_schema.map(|(schema, _)| schema),
                });
                // Over the limit, output schemas go first, the newest before the
                // others. They must never cost the user a tool.
                while total_metadata_bytes.saturating_add(output_schema_bytes)
                    > MAX_TOTAL_TOOL_METADATA_BYTES
                    && let Some((index, bytes)) = kept_output_schemas.pop()
                {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %tools[index].name,
                        limit = MAX_TOTAL_TOOL_METADATA_BYTES,
                        "ignoring mcp outputSchema: the tool list reached the aggregate \
                         metadata byte cap; structured results of this tool are not validated"
                    );
                    tools[index].output_schema = None;
                    output_schema_bytes -= bytes;
                }
                if tools.len() >= MAX_TOOLS {
                    cap_reached = true;
                    break;
                }
            }
            if cap_reached {
                break;
            }
            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty() && c.len() <= MAX_CURSOR_BYTES)
                .map(str::to_owned);
            match next_cursor {
                None => break,
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        tracing::warn!(
                            server = %self.server_id,
                            "mcp tools/list returned a repeated nextCursor; stopping pagination"
                        );
                        break;
                    }
                    cursor = Some(next);
                }
            }
        }
        self.transport.set_tool_header_bindings(header_bindings);
        self.tools_generation
            .fetch_max(listed_generation, Ordering::AcqRel);
        let changed = {
            let mut state = lock(&self.state);
            if state.tools == tools {
                false
            } else {
                state.tools.clone_from(&tools);
                true
            }
        };
        if changed {
            self.bump();
        }
        if !self.tools_are_stale() {
            self.note_reachable();
        }
        Ok(tools)
    }

    /// Asks the background loop to re-list prompts and/or resources, ignoring
    /// lists the server does not advertise.
    pub(super) fn request_catalog_refresh(&self, prompts: bool, resources: bool) {
        let (prompts, resources) = {
            let state = lock(&self.state);
            (
                prompts && state.supports_prompts,
                resources && state.supports_resources,
            )
        };
        if prompts || resources {
            self.catalog_requests.send_modify(|requests| {
                requests.prompts += u64::from(prompts);
                requests.resources += u64::from(resources);
            });
        }
    }

    /// Fetches every page of a list, applying the same page, cursor, entry, and
    /// byte caps as `tools/list`. `oldest_generation` is lowered to the oldest
    /// session that any page came from.
    async fn list_all<T>(
        &self,
        method: &'static str,
        field: &'static str,
        parse: fn(&str, &Value) -> Option<CatalogEntry<T>>,
        oldest_generation: &AtomicU64,
    ) -> McpResult<Vec<T>> {
        let mut items = Vec::new();
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut total_bytes = 0usize;
        let mut params = json!({});
        for _ in 0..MAX_LIST_PAGES {
            let (result, generation) = self
                .request_with_generation(method, Some(params), self.options.list_timeout, None)
                .await?;
            oldest_generation.fetch_min(generation, Ordering::AcqRel);
            let page = result
                .get(field)
                .and_then(Value::as_array)
                .ok_or_else(|| McpError::Protocol(format!("{method} result has no `{field}`")))?;
            let mut invalid = 0usize;
            for raw in page {
                let Some(entry) = parse(&self.server_id, raw) else {
                    invalid += 1;
                    continue;
                };
                if seen_keys.contains(&entry.key) {
                    continue;
                }
                total_bytes = total_bytes.saturating_add(entry.bytes);
                if items.len() >= MAX_CATALOG_ENTRIES || total_bytes > MAX_TOTAL_TOOL_METADATA_BYTES
                {
                    tracing::warn!(server = %self.server_id, method, "mcp list reached its size cap; truncating");
                    return Ok(items);
                }
                seen_keys.insert(entry.key);
                items.push(entry.item);
            }
            if invalid > 0 {
                tracing::warn!(server = %self.server_id, method, invalid, "skipped invalid mcp list entries");
            }
            let Some(next) = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty() && c.len() <= MAX_CURSOR_BYTES)
            else {
                break;
            };
            if !seen_cursors.insert(next.to_owned()) {
                tracing::warn!(server = %self.server_id, method, "mcp list repeated a nextCursor; stopping pagination");
                break;
            }
            params = json!({"cursor": next});
        }
        Ok(items)
    }

    /// Lists every prompt and replaces the cached list.
    pub async fn refresh_prompts(&self) -> McpResult<()> {
        self.refresh_prompts_from(&AtomicU64::new(u64::MAX)).await
    }

    pub(super) async fn refresh_prompts_from(
        &self,
        oldest_generation: &AtomicU64,
    ) -> McpResult<()> {
        let prompts = self
            .list_all("prompts/list", "prompts", parse_prompt, oldest_generation)
            .await;
        self.store_list("prompts", |state| &mut state.prompts, prompts)
    }

    /// Lists every resource and resource template and replaces both cached lists.
    pub async fn refresh_resources(&self) -> McpResult<()> {
        self.refresh_resources_from(&AtomicU64::new(u64::MAX)).await
    }

    pub(super) async fn refresh_resources_from(
        &self,
        oldest_generation: &AtomicU64,
    ) -> McpResult<()> {
        let (resources, templates) = tokio::join!(
            self.list_all(
                "resources/list",
                "resources",
                parse_resource,
                oldest_generation
            ),
            self.list_all(
                "resources/templates/list",
                "resourceTemplates",
                parse_resource_template,
                oldest_generation,
            ),
        );
        // Either list is useful alone, so keep whichever one succeeded.
        let resources = self.store_list("resources", |state| &mut state.resources, resources);
        let templates = match templates {
            // Templates are optional for servers with the `resources` capability.
            Err(McpError::Rpc { code, .. }) if code == codes::METHOD_NOT_FOUND => Ok(Vec::new()),
            other => other,
        };
        let templates = self.store_list(
            "resource templates",
            |state| &mut state.resource_templates,
            templates,
        );
        resources.and(templates)
    }

    /// Replaces a cached list, or keeps it and records why the request failed so
    /// that the server's status can show it.
    fn store_list<T: PartialEq>(
        &self,
        list: &'static str,
        slot: fn(&mut ClientState) -> &mut Vec<T>,
        result: McpResult<Vec<T>>,
    ) -> McpResult<()> {
        let (changed, outcome) = {
            let mut state = lock(&self.state);
            match result {
                Ok(items) => {
                    let had_error = state.list_errors.remove(list).is_some();
                    let cached = slot(&mut state);
                    let changed = *cached != items;
                    *cached = items;
                    (changed || had_error, Ok(()))
                }
                Err(err) => {
                    let text = err.to_string();
                    let previous = state.list_errors.insert(list, text.clone());
                    (previous.as_ref() != Some(&text), Err(err))
                }
            }
        };
        if changed {
            self.bump();
        }
        outcome
    }
}
