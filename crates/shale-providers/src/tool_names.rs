//! Deterministic, reversible MCP tool-name sanitization.
//!
//! MCP tool names may contain dots, spaces, or arbitrary Unicode and may
//! collide across servers. Every provider requires function names matching
//! `^[a-zA-Z0-9_-]{1,64}$` (Gemini additionally requires a letter or underscore
//! first). Tools are therefore exposed as `{server}__{tool}` with invalid
//! characters replaced by `_`, truncated to 64 bytes with a stable hash suffix,
//! and a reverse map resolves the wire name back to `(server_id, tool_name)`.

use std::collections::HashMap;

use shale_core::mcp::McpToolSpec;

/// Maximum function-name length accepted by all providers.
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// Separator placed between the server slug and the tool name.
pub const SERVER_SEPARATOR: &str = "__";

/// A resolved reference to a tool on a specific MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolRef {
    pub server_id: String,
    pub tool_name: String,
}

/// Bidirectional mapping between MCP tools and provider-safe wire names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolNameMap {
    forward: HashMap<ToolRef, String>,
    reverse: HashMap<String, ToolRef>,
    order: Vec<String>,
}

impl ToolNameMap {
    /// Builds a deterministic map for the given tool specs (order-sensitive on collisions).
    #[must_use]
    pub fn new(tools: &[McpToolSpec]) -> Self {
        let mut map = Self::default();
        for tool in tools {
            map.insert(&tool.server_id, &tool.name);
        }
        map
    }

    /// Registers a tool, returning its wire name. Idempotent per `(server_id, tool_name)`.
    pub fn insert(&mut self, server_id: &str, tool_name: &str) -> String {
        let key = ToolRef {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
        };
        if let Some(existing) = self.forward.get(&key) {
            return existing.clone();
        }
        let mut wire = sanitize_tool_name(server_id, tool_name);
        if self.reverse.contains_key(&wire) {
            wire = hashed_name(&wire, server_id, tool_name, 0);
            let mut salt = 1u32;
            while self.reverse.contains_key(&wire) {
                wire = hashed_name(&wire, server_id, tool_name, salt);
                salt += 1;
            }
        }
        self.forward.insert(key.clone(), wire.clone());
        self.reverse.insert(wire.clone(), key);
        self.order.push(wire.clone());
        wire
    }

    /// Resolves a wire name returned by a model back to its MCP tool.
    #[must_use]
    pub fn resolve(&self, wire_name: &str) -> Option<&ToolRef> {
        self.reverse.get(wire_name)
    }

    /// Returns the wire name for a tool, falling back to deterministic sanitization
    /// when the tool is not registered (e.g. replaying older history).
    #[must_use]
    pub fn wire_name(&self, server_id: &str, tool_name: &str) -> String {
        let key = ToolRef {
            server_id: server_id.to_owned(),
            tool_name: tool_name.to_owned(),
        };
        self.forward
            .get(&key)
            .cloned()
            .unwrap_or_else(|| sanitize_tool_name(server_id, tool_name))
    }

    /// Number of registered tools.
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Returns `true` if no tools are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Wire names in registration order.
    pub fn wire_names(&self) -> impl Iterator<Item = &str> {
        self.order.iter().map(String::as_str)
    }
}

/// Returns `true` if `name` already matches `^[A-Za-z_][A-Za-z0-9_-]{0,63}$`.
#[must_use]
pub fn is_valid_wire_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Deterministically sanitizes `{server}__{tool}` into a provider-safe function name.
#[must_use]
pub fn sanitize_tool_name(server_id: &str, tool_name: &str) -> String {
    let raw = if server_id.is_empty() {
        tool_name.to_owned()
    } else {
        format!("{server_id}{SERVER_SEPARATOR}{tool_name}")
    };
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        name.push_str("tool");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        name.insert(0, '_');
    }
    if name.len() > MAX_TOOL_NAME_LEN {
        name = hashed_name(&name, server_id, tool_name, 0);
    }
    name
}

/// Truncates `base` and appends `_{hash8}` derived from the original identity.
fn hashed_name(base: &str, server_id: &str, tool_name: &str, salt: u32) -> String {
    let hash = fnv1a64(&[
        server_id.as_bytes(),
        b"\0",
        tool_name.as_bytes(),
        b"\0",
        &salt.to_le_bytes(),
    ]);
    let suffix = format!("_{:08x}", (hash ^ (hash >> 32)) as u32);
    let keep = MAX_TOOL_NAME_LEN - suffix.len();
    // `base` is pure ASCII at this point, so byte truncation is char-safe.
    let mut out: String = base.chars().take(keep).collect();
    out.push_str(&suffix);
    out
}

fn fnv1a64(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in *part {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(server: &str, name: &str) -> McpToolSpec {
        McpToolSpec {
            server_id: server.into(),
            name: name.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            ..McpToolSpec::default()
        }
    }

    #[test]
    fn sanitizes_and_resolves() {
        let tools = vec![
            spec("filesystem", "read_file"),
            spec("my.server", "do thing.v2"),
            spec("9lives", "x"),
            spec("s", &"long_tool_name_".repeat(10)),
        ];
        let map = ToolNameMap::new(&tools);
        assert_eq!(
            map.wire_name("filesystem", "read_file"),
            "filesystem__read_file"
        );
        assert_eq!(
            map.wire_name("my.server", "do thing.v2"),
            "my_server__do_thing_v2"
        );
        assert_eq!(map.wire_name("9lives", "x"), "_9lives__x");
        for t in &tools {
            let wire = map.wire_name(&t.server_id, &t.name);
            assert!(is_valid_wire_name(&wire), "{wire}");
            let back = map.resolve(&wire).unwrap();
            assert_eq!(back.server_id, t.server_id);
            assert_eq!(back.tool_name, t.name);
        }
        // Deterministic across rebuilds.
        assert_eq!(ToolNameMap::new(&tools), map);
        assert!(map.resolve("unknown__tool").is_none());
    }

    #[test]
    fn collisions_get_distinct_names() {
        let tools = vec![spec("a.b", "c"), spec("a_b", "c"), spec("a b", "c")];
        let map = ToolNameMap::new(&tools);
        let names: std::collections::HashSet<String> = tools
            .iter()
            .map(|t| map.wire_name(&t.server_id, &t.name))
            .collect();
        assert_eq!(names.len(), 3);
        for n in &names {
            assert!(is_valid_wire_name(n));
        }
    }
}
